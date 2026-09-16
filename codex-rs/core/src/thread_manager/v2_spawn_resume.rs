use super::*;
use codex_agent_graph_store::ThreadSpawnEdgeStatus;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::mcp::ClientMcpExtensions;

struct PersistedV2SpawnResume {
    child_thread_id: ThreadId,
    parent_thread_id: ThreadId,
    session_id: SessionId,
    version: MultiAgentVersion,
    session_source: SessionSource,
    edge_status: ThreadSpawnEdgeStatus,
}

impl ThreadManager {
    /// Reloads a recorded V2-runtime child through its currently loaded immediate parent.
    ///
    /// The child keeps the existing parent-controlled reload semantics. Callers cannot supply
    /// configuration overrides, and an unavailable or unrecognized owner is an error.
    pub async fn ensure_multi_agent_v2_child_loaded(
        &self,
        child_thread_id: ThreadId,
    ) -> CodexResult<()> {
        let stored_thread = self
            .state
            .read_stored_thread(ReadThreadParams {
                thread_id: child_thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        // A host controller owns its own graph and restore policy. Never substitute
        // native registry reconstruction for the existing shared operation.
        if self.state.agent_control_factory.is_some() {
            let parent_id = stored_thread.parent_thread_id.ok_or_else(|| {
                CodexErr::InvalidRequest(format!(
                    "thread {child_thread_id} is not a recorded multi-agent child"
                ))
            })?;
            let parent = self.get_thread(parent_id).await?;
            return parent
                .session
                .services
                .agent_control
                .ensure_child_loaded(parent_id, child_thread_id)
                .await;
        }
        let (history_revision, history) = match stored_thread.history_mode {
            ThreadHistoryMode::Legacy => {
                let history = self
                    .state
                    .read_stored_thread(ReadThreadParams {
                        thread_id: child_thread_id,
                        include_archived: true,
                        include_history: true,
                    })
                    .await?
                    .history
                    .ok_or(CodexErr::ThreadNotFound(child_thread_id))?;
                (history.revision, history.items)
            }
            ThreadHistoryMode::Paginated => {
                let history = self
                    .state
                    .load_latest_model_context(LoadThreadHistoryParams {
                        thread_id: child_thread_id,
                        include_archived: true,
                    })
                    .await?;
                (history.revision, history.items)
            }
        };
        let history = InitialHistory::Resumed(ResumedHistory {
            history_revision,
            conversation_id: child_thread_id,
            history: Arc::new(history),
            rollout_path: stored_thread.rollout_path,
        });
        let Some(resume) = self.state.persisted_v2_spawn_resume(&history).await? else {
            return Err(CodexErr::InvalidRequest(format!(
                "thread {child_thread_id} is not a recorded multi-agent child"
            )));
        };
        let parent_thread_id = resume.parent_thread_id;
        let parent = self.get_thread(parent_thread_id).await.map_err(|_| {
            CodexErr::InvalidRequest(format!(
                "cannot resume multi-agent child {child_thread_id}: parent {parent_thread_id} is not loaded; resume the parent first"
            ))
        })?;
        if parent.multi_agent_version() != Some(resume.version) {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot resume multi-agent child {child_thread_id}: parent {parent_thread_id} is running a different agent version"
            )));
        }
        if parent.session.services.agent_control.identity() != resume.session_id {
            return Err(CodexErr::InvalidRequest(
                "recorded child belongs to a different owning control session".to_string(),
            ));
        }
        parent
            .session
            .services
            .agent_control
            .ensure_child_loaded(parent_thread_id, child_thread_id)
            .await
    }

    pub(super) async fn agent_control_for_resumed_history(
        &self,
        config: &Config,
        history: &InitialHistory,
    ) -> CodexResult<LocalAgentControl> {
        let fallback = || self.agent_control_for_config(config);
        let InitialHistory::Resumed(resumed) = history else {
            return Ok(fallback());
        };
        if self.state.agent_control_factory.is_some()
            || !history
                .get_multi_agent_version()
                .is_some_and(MultiAgentVersion::uses_v2_runtime)
            || history.get_resumed_parent_thread_id().is_some()
            || history
                .get_resumed_session_sources()
                .is_some_and(|(source, _)| source.is_non_root_agent())
        {
            return Ok(fallback());
        }
        let session_id = resumed
            .history
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::SessionMeta(meta) if meta.meta.id == resumed.conversation_id => {
                    Some(meta.meta.session_id)
                }
                _ => None,
            })
            .unwrap_or_else(|| resumed.conversation_id.into());
        Ok(self
            .retained_native_control_for_session(session_id)
            .await?
            .unwrap_or_else(fallback))
    }

    /// Recover one coherent live native tree, never choose an arbitrary descendant registry.
    pub(super) async fn retained_native_control_for_session(
        &self,
        session_id: SessionId,
    ) -> CodexResult<Option<LocalAgentControl>> {
        self.state.ensure_native_agent_control()?;
        let threads = self.state.threads.read().await;
        let mut retained: Option<LocalAgentControl> = None;
        for thread in threads
            .values()
            .filter(|thread| thread.is_running() && thread.session.session_id() == session_id)
        {
            let current = thread
                .session
                .services
                .local_agent_runtime
                .control(session_id);
            if retained
                .as_ref()
                .is_some_and(|owner| !owner.runtime.shares_tree_with(&current.runtime))
            {
                return Err(CodexErr::InvalidRequest(
                    "live descendants disagree about the resumed root's control; close the conflicting runtimes first".to_string(),
                ));
            }
            retained = Some(current);
        }
        Ok(retained)
    }

    pub(super) async fn try_resume_persisted_v2_spawn(
        &self,
        config: &Config,
        initial_history: &InitialHistory,
        client_mcp_extensions: &ClientMcpExtensions,
    ) -> CodexResult<Option<NewThread>> {
        let state = Arc::clone(&self.state);
        let config = config.clone();
        let history = initial_history.clone();
        let extensions = client_mcp_extensions.clone();
        tokio::spawn(async move {
            state
                .try_resume_persisted_v2_spawn(&config, &history, &extensions)
                .await
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("restoration worker failed: {error}")))?
    }
}

impl ThreadManagerState {
    /// Resume a persisted V2 spawned child through its live owning control plane.
    ///
    /// A graph-backed child must not fall through to generic cold resume once its persisted
    /// parent/child edge has been recognized. Doing so would construct a detached `AgentControl`
    /// and leave path routing, completion delivery, and residency accounting split across two
    /// control planes. When the direct parent or its matching control identity is unavailable,
    /// return a recoverable error so callers can resume the owner chain first.
    pub(super) async fn try_resume_persisted_v2_spawn(
        self: &Arc<Self>,
        config: &Config,
        initial_history: &InitialHistory,
        client_mcp_extensions: &ClientMcpExtensions,
    ) -> CodexResult<Option<NewThread>> {
        // Generic host resumes keep the selected factory. Local graph metadata does not
        // authorize replacing a host backend with a concrete local controller.
        if self.agent_control_factory.is_some()
            || initial_history.get_multi_agent_version() != Some(MultiAgentVersion::V2)
        {
            return Ok(None);
        }
        let Some(initial_resume) = self.persisted_v2_spawn_resume(initial_history).await? else {
            return Ok(None);
        };
        let resume_lock = self.v2_spawn_resume_lock(initial_resume.child_thread_id);
        let _resume_guard = resume_lock.lock_owned().await;
        self.ensure_membership_mutation_allowed(initial_resume.child_thread_id)
            .await?;
        self.check_restoration_fence(initial_resume.child_thread_id)?;
        let Some(resume) = self.persisted_v2_spawn_resume(initial_history).await? else {
            return Ok(None);
        };

        let parent_thread = self
            .get_thread(resume.parent_thread_id)
            .await
            .map_err(|_| {
                CodexErr::InvalidRequest(format!(
                    "cannot resume spawned V2 child {} while its direct parent {} is not loaded; resume the parent or owning root chain first",
                    resume.child_thread_id, resume.parent_thread_id
                ))
            })?;
        parent_thread.ensure_not_unloading()?;
        if parent_thread.multi_agent_version() != Some(MultiAgentVersion::V2) {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot resume spawned V2 child {} through parent {} because the parent is not running Multi-Agent V2",
                resume.child_thread_id, resume.parent_thread_id
            )));
        }

        let owner = parent_thread
            .session
            .services
            .local_agent_runtime
            .control(parent_thread.session.session_id());
        let expected_parent_path = parent_thread
            .session_source
            .get_agent_path()
            .unwrap_or_else(AgentPath::root);
        let owner_has_parent_identity = owner
            .get_agent_metadata(resume.parent_thread_id)
            .is_some_and(|metadata| metadata.agent_path.as_ref() == Some(&expected_parent_path));
        if owner.session_id() != resume.session_id || !owner_has_parent_identity {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot resume spawned V2 child {} because the loaded parent {} is not attached to its persisted owning control plane; resume the owner chain first",
                resume.child_thread_id, resume.parent_thread_id
            )));
        }

        let session_source = if self
            .current_agent_alias(resume.child_thread_id)
            .await?
            .is_some()
        {
            owner
                .canonical_controlled_resume_source(
                    resume.child_thread_id,
                    resume.session_source.clone(),
                )
                .await?
        } else {
            resume.session_source.clone()
        };
        let restored_thread = match resume.edge_status {
            ThreadSpawnEdgeStatus::Open => {
                owner
                    .ensure_v2_agent_loaded_from_history(
                        config.clone(),
                        resume.child_thread_id,
                        session_source.clone(),
                        initial_history.clone(),
                        client_mcp_extensions.clone(),
                        Arc::clone(&parent_thread),
                    )
                    .await?
            }
            ThreadSpawnEdgeStatus::Closed => {
                owner
                    .resume_v2_agent_from_history(
                        config.clone(),
                        resume.child_thread_id,
                        session_source,
                        initial_history.clone(),
                        client_mcp_extensions.clone(),
                        Arc::clone(&parent_thread),
                    )
                    .await?
            }
        };
        Ok(Some(NewThread {
            thread_id: resume.child_thread_id,
            session_configured: restored_thread
                .startup_metadata()
                .to_session_configured_event(),
            thread: restored_thread,
        }))
    }
}

impl ThreadManagerState {
    async fn persisted_v2_spawn_resume(
        &self,
        initial_history: &InitialHistory,
    ) -> CodexResult<Option<PersistedV2SpawnResume>> {
        resolve_persisted_v2_spawn_resume(initial_history, self.agent_graph_store()).await
    }
}

impl ThreadManagerState {
    /// Apply exact-runtime bookkeeping while the matching runtime is removed.
    pub(crate) async fn remove_thread_if_matches_with(
        &self,
        thread_id: &ThreadId,
        expected: &Arc<CodexThread>,
        on_remove: impl FnOnce() + Send,
    ) -> Option<Arc<CodexThread>> {
        self.remove_thread_with_authority(
            thread_id,
            expected,
            super::loaded_subtree::ThreadRemovalAuthority::Ordinary,
            on_remove,
        )
        .await
    }

    pub(crate) async fn remove_thread_with_authority(
        &self,
        thread_id: &ThreadId,
        expected: &Arc<CodexThread>,
        authority: super::loaded_subtree::ThreadRemovalAuthority,
        on_remove: impl FnOnce() + Send,
    ) -> Option<Arc<CodexThread>> {
        let mut threads = self.threads.write().await;
        if matches!(
            authority,
            super::loaded_subtree::ThreadRemovalAuthority::Ordinary
        ) && expected.ensure_not_unloading().is_err()
        {
            return None;
        }
        if threads
            .get(thread_id)
            .is_some_and(|thread| Arc::ptr_eq(thread, expected))
        {
            expected.session.prepare_for_thread_removal();
            let removed = threads.remove(thread_id);
            if let Some(thread) = &removed {
                thread.session.services.mcp_runtime.revoke_ema();
                on_remove();
            }
            removed
        } else {
            None
        }
    }

    pub(crate) async fn run_if_thread_absent(
        &self,
        thread_id: ThreadId,
        action: impl FnOnce() + Send,
    ) {
        let threads = self.threads.write().await;
        if !threads.contains_key(&thread_id) {
            action();
        }
    }

    pub(crate) async fn publish_restored_thread(
        &self,
        thread: &Arc<CodexThread>,
        parent: Option<&Arc<CodexThread>>,
        commit_metadata: impl FnOnce() -> CodexResult<()> + Send,
    ) -> CodexResult<()> {
        let config = thread.session.get_config().await;
        let ema_cancellation = config.config_layer_stack.mcp_ema_cancellation().clone();
        let pending_service_tier = if self.agent_control_factory.is_some()
            || matches!(
                &thread.session.agent_runtime,
                crate::agent::host::AgentRuntimeServices::Host(services)
                    if services.service_tier.is_some()
            ) {
            thread.session.lock_pending_service_tier().await
        } else {
            None
        };
        let thread_id = thread.session.thread_id();
        // Completion tickets keep the committed runtime alive through host acceptance,
        // but the registry write guard must end lexically before awaiting that receipt.
        let (tier_acceptance, _thread_admission, _parent_admission) = {
            let mut registry = self.threads.state.write().await;
            let check_guardian = !thread.session_source.is_internal();
            let policy_binding = (check_guardian && config.guardian_policy_revision != 0)
                .then(|| config.config_layer_stack.guardian_policy_binding())
                .flatten()
                .map(codex_config::CloudConfigBundleBinding::read);
            if check_guardian
                && (registry.pending_guardian_refresh().is_some()
                    || registry.published_guardian_revision > config.guardian_policy_revision
                    || policy_binding.as_ref().is_some_and(|binding| {
                        binding.status != codex_config::CloudConfigBundleBindingStatus::Current
                    }))
            {
                return Err(CodexErr::InvalidRequest(
                    "Guardian policy changed during restoration; retry resuming the thread".into(),
                ));
            }
            let threads = &mut registry.threads;
            if let Some(parent) = parent
                && (!parent.is_running()
                    || !threads
                        .get(&parent.session.thread_id())
                        .is_some_and(|current| Arc::ptr_eq(current, parent)))
            {
                return Err(CodexErr::InvalidRequest(
                    "restoration owner changed while loading the child".to_string(),
                ));
            }
            if threads
                .get(&thread_id)
                .is_some_and(|current| !Arc::ptr_eq(current, thread))
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "thread {thread_id} was replaced while restoring"
                )));
            }
            thread.session.submission_admission.check_ready()?;
            let _thread_admission = thread
                .session
                .submission_admission
                .try_accept_completion_delivery()
                .ok_or_else(|| {
                    CodexErr::InvalidRequest("restored runtime is closing".to_string())
                })?;
            let _parent_admission = if let Some(parent) = parent {
                parent.session.submission_admission.check_ready()?;
                Some(
                    parent
                        .session
                        .submission_admission
                        .try_accept_completion_delivery()
                        .ok_or_else(|| {
                            CodexErr::InvalidRequest("restoration owner is closing".to_string())
                        })?,
                )
            } else {
                None
            };
            commit_metadata()?;
            let tier_acceptance = pending_service_tier.and_then(|(mut state, update)| {
                state.service_tier_acceptance =
                    crate::agent::host::propagate_config_update(&thread.session, update);
                state.shared_service_tier_pending = false;
                state.service_tier_acceptance.clone()
            });
            ema_cancellation.publish();
            threads.insert(thread_id, Arc::clone(thread));
            (tier_acceptance, _thread_admission, _parent_admission)
        };
        // Publication is already committed. Cancellation only abandons the acceptance wait.
        if let Some(accepted) = tier_acceptance {
            let _ = accepted.await;
        }
        if self.agent_control_factory.is_none() {
            let control = thread
                .session
                .services
                .local_agent_runtime
                .control(thread.session.session_id());
            control.schedule_mailbox_final_subscription_recovery(thread.session.presentation_id());
        }
        Ok(())
    }
}

async fn resolve_persisted_v2_spawn_resume(
    initial_history: &InitialHistory,
    agent_graph_store: Option<Arc<dyn AgentGraphStore>>,
) -> CodexResult<Option<PersistedV2SpawnResume>> {
    let InitialHistory::Resumed(resumed) = initial_history else {
        return Ok(None);
    };
    let Some(version) = initial_history
        .get_multi_agent_version()
        .filter(|version| version.uses_v2_runtime())
    else {
        return Ok(None);
    };
    let Some(session_meta) = resumed.history.iter().rev().find_map(|item| match item {
        RolloutItem::SessionMeta(meta_line) if meta_line.meta.id == resumed.conversation_id => {
            Some(&meta_line.meta)
        }
        RolloutItem::SessionMeta(_)
        | RolloutItem::DynamicToolsUpdated { .. }
        | RolloutItem::RealtimeItem(_)
        | RolloutItem::ResponseItem(_)
        | RolloutItem::InterAgentCommunication(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::AgentResponseObservation(_)
        | RolloutItem::Compacted(_)
        | RolloutItem::RetainedContext(_)
        | RolloutItem::TokenUsageRecord(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::SecurityRiskScore(_)
        | RolloutItem::EventMsg { .. } => None,
    }) else {
        return Ok(None);
    };
    if !session_meta.source.is_non_root_agent()
        && agent_graph_store
            .as_ref()
            .is_none_or(|graph| !graph.supports_agent_aliases())
    {
        return Ok(None);
    }
    let agent_graph_store = agent_graph_store.ok_or_else(|| {
        CodexErr::InvalidRequest(format!(
            "cannot resume spawned V2 child {} because its persisted agent graph is unavailable; restore the graph state and retry",
            resumed.conversation_id
        ))
    })?;
    let alias = if agent_graph_store.supports_agent_aliases() {
        agent_graph_store
            .find_current_agent_alias_by_thread(resumed.conversation_id)
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?
    } else {
        None
    };
    let (session_id, parent_thread_id) = match alias {
        Some(alias) if ThreadId::from(alias.session_id) == resumed.conversation_id => {
            return Ok(None);
        }
        Some(alias) => {
            let parent = agent_graph_store
                .find_thread_spawn_parent(resumed.conversation_id)
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?
                .ok_or_else(|| {
                    CodexErr::InvalidRequest("owned V2 child has no parent edge".into())
                })?;
            (alias.session_id, parent)
        }
        None => match session_meta.source.parent_thread_id() {
            Some(parent) => (session_meta.session_id, parent),
            None => return Ok(None),
        },
    };

    let closed_children = agent_graph_store
        .list_thread_spawn_children(parent_thread_id, Some(ThreadSpawnEdgeStatus::Closed))
        .await
        .map_err(|err| {
            CodexErr::Fatal(format!(
                "failed to inspect closed thread-spawn edge for {}: {err}",
                resumed.conversation_id
            ))
        })?;
    let edge_status = if closed_children.contains(&resumed.conversation_id) {
        ThreadSpawnEdgeStatus::Closed
    } else {
        let open_children = agent_graph_store
            .list_thread_spawn_children(parent_thread_id, Some(ThreadSpawnEdgeStatus::Open))
            .await
            .map_err(|err| {
                CodexErr::Fatal(format!(
                    "failed to inspect open thread-spawn edge for {}: {err}",
                    resumed.conversation_id
                ))
            })?;
        if !open_children.contains(&resumed.conversation_id) {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot resume spawned V2 child {} because its persisted thread-spawn edge from parent {parent_thread_id} is missing; restore the graph state and retry",
                resumed.conversation_id
            )));
        }
        ThreadSpawnEdgeStatus::Open
    };

    Ok(Some(PersistedV2SpawnResume {
        child_thread_id: resumed.conversation_id,
        parent_thread_id,
        session_id,
        version,
        session_source: session_meta.source.clone(),
        edge_status,
    }))
}

#[cfg(test)]
#[path = "v2_spawn_resume_tests.rs"]
mod tests;

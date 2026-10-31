//! Reopens an agent only when its runtime is absent, then returns its effective state.
//! Restores recorded ancestor ownership before loading a suspended descendant.

use super::LocalAgentControl;
use super::residency::is_v2_resident_session_source;
use super::restore_environments::explicit_workspace_environments;
use super::restore_metadata::apply_restored_agent_model;
use super::restore_metadata::apply_restored_v2_agent_role;
use super::resume_role::apply_resumed_agent_role;
use super::user_resume::RestoredAgent;
use super::user_resume::ResumeAuthority;
use super::*;
use crate::CodexThread;
use crate::agent::history::load_agent_model_context;
use crate::agent::types::LiveAgent;
use crate::config::Config;
use crate::thread_manager::LoadedSuspendedAgent;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_thread_store::ReadThreadParams;
use std::collections::HashSet;
use std::sync::Arc;

impl LocalAgentControl {
    /// Load ancestors first so each child inherits its actual parent's runtime and permissions.
    pub(crate) async fn load_suspended_child(
        &self,
        root: &Arc<CodexThread>,
        child_id: ThreadId,
    ) -> CodexResult<LoadedSuspendedAgent> {
        let root_id = root.startup_metadata().thread_id;
        if child_id == root_id
            || !root
                .multi_agent_version()
                .is_some_and(MultiAgentVersion::uses_v2_runtime)
        {
            return Err(CodexErr::InvalidRequest(
                "expected a named V2 descendant".to_owned(),
            ));
        }
        let state = self.runtime.upgrade()?;
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        let mut id = child_id;
        while id != root_id {
            if !visited.insert(id) {
                return Err(CodexErr::InvalidRequest(
                    "cycle in stored agent ancestry".into(),
                ));
            }
            let stored = state
                .read_stored_thread(ReadThreadParams {
                    thread_id: id,
                    include_archived: false,
                    include_history: false,
                })
                .await?;
            let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                agent_path: Some(path),
                ..
            }) = &stored.source
            else {
                return Err(CodexErr::InvalidRequest(format!(
                    "thread {id} is not a named child of {root_id}"
                )));
            };
            if stored
                .parent_thread_id
                .is_some_and(|parent| parent != *parent_thread_id)
                || stored
                    .agent_path
                    .as_deref()
                    .is_some_and(|name| name != path.as_str())
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "inconsistent stored ancestry for {id}"
                )));
            }
            chain.push(id);
            id = *parent_thread_id;
        }
        chain.reverse();
        let mut thread = Arc::clone(root);
        let mut residency = None;
        for id in chain {
            let config = thread.session.get_config().await;
            // Usually root resume registered the name from the graph. This also handles
            // stores without a graph, using the same identity restoration path.
            self.restore_agent_identities(&config, &state, vec![id])
                .await;
            let config = config.as_ref().clone();
            let pin = if thread.multi_agent_version() == Some(MultiAgentVersion::V3) {
                self.ensure_v3_agent_loaded(config, id, Some(thread))
                    .await?
            } else {
                self.ensure_v2_agent_loaded(config, id, Some(thread))
                    .await?
            };
            thread = state.get_thread(id).await?;
            // Hold the final child's residency until the caller can start its recovery.
            if id == child_id {
                residency = pin;
            }
        }
        Ok(LoadedSuspendedAgent {
            thread,
            _residency: residency,
        })
    }

    pub(crate) async fn resume_agent(
        &self,
        config: Config,
        thread_id: ThreadId,
        source: SessionSource,
    ) -> CodexResult<(LiveAgent, Arc<CodexThread>)> {
        let manager = self.runtime.upgrade()?;
        let thread = match manager.get_thread(thread_id).await {
            Ok(thread)
                if !thread.session_source().is_internal()
                    && thread.session.session_id() == self.session_id() =>
            {
                thread
            }
            Ok(_) => return Err(CodexErr::ThreadNotFound(thread_id)),
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
                Box::pin(self.resume_agent_tree_from_rollout(
                    config,
                    thread_id,
                    source,
                    self.session_id(),
                ))
                .await?
            }
            Err(err) => return Err(err),
        };
        let agent = LiveAgent {
            thread_id,
            metadata: self.get_agent_metadata(thread_id).unwrap_or_default(),
            status: thread.agent_status().await,
        };
        Ok((agent, thread))
    }

    pub(crate) async fn ensure_resume_history_in_session(
        &self,
        thread_id: ThreadId,
        history: &[RolloutItem],
        session_id: SessionId,
    ) -> CodexResult<()> {
        if self.resume_history_session_id(thread_id, history).await? != session_id {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        Ok(())
    }

    pub(super) async fn resume_history_session_id(
        &self,
        thread_id: ThreadId,
        history: &[RolloutItem],
    ) -> CodexResult<SessionId> {
        let meta = history
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::SessionMeta(line) if line.meta.id == thread_id => Some(&line.meta),
                _ => None,
            })
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        if meta.source.is_internal() {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        self.resolve_agent_session_id(thread_id, Some(meta))
            .await?
            .ok_or(CodexErr::ThreadNotFound(thread_id))
    }

    /// Resume a saved agent and its open V1 descendants.
    pub(super) async fn resume_agent_tree_from_rollout(
        &self,
        config: Config,
        thread_id: ThreadId,
        session_source: SessionSource,
        required_session_id: SessionId,
    ) -> CodexResult<Arc<CodexThread>> {
        let _membership = self.runtime.admit_start()?;
        self.runtime.upgrade()?.check_restoration_fence(thread_id)?;
        let restored = Box::pin(self.resume_single_agent_from_rollout(
            config.clone(),
            thread_id,
            session_source,
            required_session_id,
        ))
        .await?;
        let root_depth = thread_spawn_depth(restored.thread.session_source()).unwrap_or(0);
        self.restore_open_agent_descendants(
            &config,
            &restored.thread,
            root_depth,
            restored.version,
        )
        .await?;
        Ok(restored.thread)
    }

    pub(super) async fn restore_open_agent_descendants(
        &self,
        config: &Config,
        resumed_thread: &Arc<CodexThread>,
        root_depth: i32,
        resumed_multi_agent_version: MultiAgentVersion,
    ) -> CodexResult<()> {
        let thread_id = resumed_thread.session.thread_id();
        let state = self.runtime.upgrade()?;
        if config.multi_agent_version_from_features().uses_v2_runtime()
            || resumed_multi_agent_version.uses_v2_runtime()
        {
            return Ok(());
        }
        let Some(agent_graph_store) = state.agent_graph_store() else {
            return Ok(());
        };
        let owner = self.runtime.control(resumed_thread.session.session_id());

        let mut resume_queue = VecDeque::from([(thread_id, root_depth)]);
        let mut visited = HashSet::from([thread_id]);
        while let Some((parent_thread_id, parent_depth)) = resume_queue.pop_front() {
            let child_ids = match agent_graph_store
                .list_thread_spawn_children(
                    parent_thread_id,
                    Some(codex_agent_graph_store::ThreadSpawnEdgeStatus::Open),
                )
                .await
            {
                Ok(child_ids) => child_ids,
                Err(err) => {
                    warn!(
                        "failed to load persisted thread-spawn children for {parent_thread_id}: {err}"
                    );
                    continue;
                }
            };

            for child_thread_id in child_ids {
                if !visited.insert(child_thread_id) {
                    return Err(CodexErr::InvalidRequest(
                        "cyclic persisted agent subtree".into(),
                    ));
                }
                let child_depth = parent_depth
                    .checked_add(1)
                    .ok_or_else(|| CodexErr::InvalidRequest("agent depth overflow".into()))?;
                let child_resumed = if let Ok(thread) = state.get_thread(child_thread_id).await {
                    !thread.session_source().is_internal()
                        && thread.session.session_id() == owner.session_id()
                } else {
                    let child_session_source =
                        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                            parent_thread_id,
                            depth: child_depth,
                            agent_path: None,
                            agent_nickname: None,
                            agent_role: None,
                        });
                    match Box::pin(owner.resume_single_agent_from_rollout(
                        config.clone(),
                        child_thread_id,
                        child_session_source,
                        owner.session_id(),
                    ))
                    .await
                    {
                        Ok(_) => true,
                        Err(err) => {
                            warn!("failed to resume descendant thread {child_thread_id}: {err}");
                            false
                        }
                    }
                };
                if child_resumed {
                    resume_queue.push_back((child_thread_id, child_depth));
                }
            }
        }

        Ok(())
    }

    pub(crate) async fn resume_v2_agent_from_history(
        &self,
        config: Config,
        thread_id: ThreadId,
        session_source: SessionSource,
        initial_history: InitialHistory,
        client_mcp_extensions: ClientMcpExtensions,
        parent: Arc<CodexThread>,
    ) -> CodexResult<Arc<CodexThread>> {
        let session_id = parent.session.session_id();
        let authority = if self
            .current_agent_alias(thread_id)
            .await?
            .is_some_and(|alias| alias.session_id == session_id)
        {
            ResumeAuthority::Controlled
        } else {
            ResumeAuthority::Recorded
        };
        let restored = Box::pin(self.resume_single_agent_from_rollout_unlocked(
            config,
            thread_id,
            session_source,
            session_id,
            Some(initial_history),
            Some(client_mcp_extensions),
            Some(parent),
            authority,
        ))
        .await?;
        if restored.version != MultiAgentVersion::V2 {
            return Err(CodexErr::InvalidRequest(format!(
                "persisted spawned child {thread_id} is not running Multi-Agent V2"
            )));
        }
        Ok(restored.thread)
    }

    async fn resume_single_agent_from_rollout(
        &self,
        config: Config,
        thread_id: ThreadId,
        session_source: SessionSource,
        required_session_id: SessionId,
    ) -> CodexResult<RestoredAgent> {
        let control = self.clone();
        let membership = self.runtime.admit_start()?;
        tokio::spawn(async move {
            let _membership = membership;
            let state = control.runtime.upgrade()?;
            let lock = state.v2_spawn_resume_lock(thread_id);
            let _guard = lock.lock_owned().await;
            let (session_source, authority) = match control.current_agent_alias(thread_id).await? {
                Some(alias) if alias.session_id == required_session_id => {
                    // Resolve descendant identity under the same lock as restoration.
                    let source = control
                        .canonical_controlled_resume_source(thread_id, session_source)
                        .await?;
                    (source, ResumeAuthority::ModelControlled)
                }
                Some(_) => return Err(CodexErr::ThreadNotFound(thread_id)),
                None => (session_source, ResumeAuthority::Recorded),
            };
            control
                .resume_single_agent_from_rollout_unlocked(
                    config,
                    thread_id,
                    session_source,
                    required_session_id,
                    /*initial_history_override*/ None,
                    /*client_mcp_extensions_override*/ None,
                    /*expected_parent*/ None,
                    authority,
                )
                .await
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("agent restoration worker failed: {error}")))?
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the locked restoration boundary keeps history, MCP overrides, the exact parent, and lifecycle authority explicit"
    )]
    pub(super) async fn resume_single_agent_from_rollout_unlocked(
        &self,
        mut config: Config,
        thread_id: ThreadId,
        session_source: SessionSource,
        required_session_id: SessionId,
        initial_history_override: Option<InitialHistory>,
        client_mcp_extensions_override: Option<ClientMcpExtensions>,
        expected_parent: Option<Arc<CodexThread>>,
        authority: ResumeAuthority,
    ) -> CodexResult<RestoredAgent> {
        let state = self.runtime.upgrade()?;
        state.ensure_membership_mutation_allowed(thread_id).await?;
        state.check_restoration_fence(thread_id)?;
        if state.get_thread(thread_id).await.is_ok() {
            return Err(CodexErr::InvalidRequest(format!(
                "thread {thread_id} is already loaded; use its current runtime"
            )));
        }
        if matches!(
            authority,
            ResumeAuthority::Controlled | ResumeAuthority::ModelControlled
        ) {
            self.require_current_agent_ownership(thread_id).await?;
        }
        self.sync_durable_agent_nickname_reservations().await?;
        let stored_thread = state
            .read_stored_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        if stored_thread.source.is_internal() {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let stored_model = stored_thread.model.clone();
        let created_at = stored_thread.created_at;
        let stored_model_provider = stored_thread.model_provider.clone();
        let stored_reasoning_effort = stored_thread.reasoning_effort.clone();
        let stored_service_tier = stored_thread.service_tier.clone();
        let (
            resumed_agent_path,
            resumed_agent_nickname,
            resumed_agent_role,
            stored_source,
            stored_parent_thread_id,
            initial_history,
        ) = match initial_history_override {
            Some(initial_history) => {
                let stored_source = initial_history
                    .get_resumed_session_sources()
                    .map(|(session_source, _)| session_source)
                    .unwrap_or_else(|| session_source.clone());
                let stored_parent_thread_id = initial_history
                    .get_resumed_parent_thread_id()
                    .or_else(|| stored_source.parent_thread_id());
                (
                    None,
                    None,
                    None,
                    stored_source,
                    stored_parent_thread_id,
                    initial_history,
                )
            }
            None => {
                let resumed_agent_path = stored_thread
                    .agent_path
                    .as_deref()
                    .map(AgentPath::try_from)
                    .transpose()
                    .map_err(|err| {
                        CodexErr::InvalidRequest(format!("invalid stored agent path: {err}"))
                    })?;
                let history =
                    load_agent_model_context(&state, thread_id, stored_thread.history_mode).await?;
                (
                    resumed_agent_path,
                    stored_thread.agent_nickname,
                    stored_thread.agent_role,
                    stored_thread.source,
                    stored_thread.parent_thread_id,
                    InitialHistory::Resumed(ResumedHistory {
                        history_revision: history.revision,
                        conversation_id: thread_id,
                        history: Arc::new(history.items),
                        rollout_path: stored_thread.rollout_path,
                    }),
                )
            }
        };
        let InitialHistory::Resumed(resumed) = &initial_history else {
            return Err(CodexErr::ThreadNotFound(thread_id));
        };
        if resumed.conversation_id != thread_id {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let history_session_id = self
            .resume_history_session_id(thread_id, &resumed.history)
            .await?;
        // A controlled resume validated the current alias above. An explicit transfer must
        // compare and publish its graph owner before the deferred runtime becomes visible.
        if matches!(authority, ResumeAuthority::Recorded)
            && history_session_id != required_session_id
        {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let canonical_session_source = initial_history
            .get_resumed_session_sources()
            .map(|(session_source, _)| session_source);
        let persisted_session_source = canonical_session_source
            .clone()
            .unwrap_or_else(|| stored_source.clone());
        if initial_history.get_multi_agent_version() == Some(MultiAgentVersion::V3)
            && persisted_session_source.is_non_root_agent()
        {
            return Err(CodexErr::InvalidRequest(
                "V3 worker restoration requires its native parent route".into(),
            ));
        }
        let expected_rollout_path = resumed.rollout_path.clone();
        let multi_agent_version = state
            .effective_multi_agent_version_for_spawn(
                &initial_history,
                Some(&session_source),
                stored_parent_thread_id,
                /*forked_from_thread_id*/ None,
                &config,
            )
            .await;
        if multi_agent_version == MultiAgentVersion::V1
            && let Some(role_name) = resumed_agent_role.as_deref()
        {
            // Reapply bounded role restrictions before restoring the child's persisted routing.
            // Caller model settings do not silently replace a saved per-spawn selection.
            let model_settings = (
                config.model.clone(),
                config.model_reasoning_effort.clone(),
                config.model_reasoning_summary,
            );
            apply_resumed_agent_role(&mut config, role_name).await?;
            (
                config.model,
                config.model_reasoning_effort,
                config.model_reasoning_summary,
            ) = model_settings;
        }
        if initial_history.get_multi_agent_version() == Some(MultiAgentVersion::V2)
            && multi_agent_version != MultiAgentVersion::V2
        {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot restore persisted V2 child {thread_id} while agents are disabled"
            )));
        }
        let agent_max_threads = self.runtime.subagent_limit(&config, multi_agent_version);
        let resume_uses_v2_residency = multi_agent_version == MultiAgentVersion::V2
            && is_v2_resident_session_source(&session_source);
        let reservation_max_threads = if resume_uses_v2_residency {
            None
        } else {
            agent_max_threads
        };
        let retained_metadata = self.runtime.registry.agent_metadata_for_thread(thread_id);
        let mut reservation = if retained_metadata.is_some() {
            None
        } else {
            Some(
                self.runtime
                    .registry
                    .reserve_spawn_slot(reservation_max_threads)?,
            )
        };
        let (session_source, agent_metadata, register_resumed_agent) = match session_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                mut agent_path,
                agent_role,
                agent_nickname,
            }) => {
                if matches!(authority, ResumeAuthority::Transfer { .. }) {
                    // Transfer changes the parent, not the recorded child's lifecycle name.
                    // Preserve V1's absent path; pathless V2 uses the same deterministic name
                    // as canonical controlled resume, so closing/reloading cannot rename it.
                    let parent_path = self
                        .get_agent_metadata(parent_thread_id)
                        .and_then(|metadata| metadata.agent_path);
                    let recorded_path = persisted_session_source
                        .get_agent_path()
                        .or_else(|| resumed_agent_path.clone());
                    agent_path = match (parent_path, recorded_path) {
                        (Some(parent), Some(recorded)) => Some(
                            parent
                                .join(recorded.name())
                                .map_err(CodexErr::InvalidRequest)?,
                        ),
                        (Some(parent), None) if multi_agent_version == MultiAgentVersion::V2 => {
                            Some(
                                parent
                                    .join(&format!("agent_{thread_id}").replace('-', "_"))
                                    .map_err(CodexErr::InvalidRequest)?,
                            )
                        }
                        (_, path) => path,
                    };
                }
                if let Some(retained) = &retained_metadata {
                    let (agent_path, agent_nickname, agent_role) =
                        if matches!(authority, ResumeAuthority::Recorded) {
                            if let Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                                agent_path,
                                agent_nickname,
                                agent_role,
                                ..
                            })) = &canonical_session_source
                            {
                                (
                                    agent_path.clone(),
                                    agent_nickname.clone(),
                                    agent_role.clone(),
                                )
                            } else {
                                (
                                    agent_path.or(resumed_agent_path),
                                    agent_nickname.or(resumed_agent_nickname),
                                    agent_role.or(resumed_agent_role),
                                )
                            }
                        } else {
                            let nickname = if matches!(authority, ResumeAuthority::Transfer { .. })
                            {
                                self.find_session_agent_alias(thread_id)
                                    .await?
                                    .and_then(|alias| alias.nickname)
                                    .or(agent_nickname)
                            } else {
                                agent_nickname
                            };
                            (agent_path, nickname, agent_role.or(resumed_agent_role))
                        };
                    let metadata = AgentMetadata {
                        agent_id: Some(thread_id),
                        agent_path: agent_path.clone(),
                        agent_nickname: agent_nickname.clone(),
                        agent_role: agent_role.clone(),
                        last_task_message: retained.last_task_message.clone(),
                    };
                    (
                        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                            parent_thread_id,
                            depth,
                            agent_path,
                            agent_nickname,
                            agent_role,
                        }),
                        metadata,
                        true,
                    )
                } else if !matches!(authority, ResumeAuthority::Recorded) {
                    let reservation = reservation.as_mut().ok_or_else(|| {
                        CodexErr::Fatal("missing restored agent reservation".into())
                    })?;
                    let agent_nickname = if matches!(authority, ResumeAuthority::Transfer { .. }) {
                        self.find_session_agent_alias(thread_id)
                            .await?
                            .and_then(|alias| alias.nickname)
                            .or(agent_nickname)
                    } else {
                        agent_nickname
                    };
                    let (source, metadata) = self.prepare_thread_spawn(
                        reservation,
                        &config,
                        parent_thread_id,
                        depth,
                        agent_path,
                        agent_role.or(resumed_agent_role),
                        agent_nickname,
                    )?;
                    (source, metadata, true)
                } else if let Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    agent_path,
                    agent_role,
                    agent_nickname,
                    ..
                })) = canonical_session_source
                {
                    let reservation = reservation.as_mut().ok_or_else(|| {
                        CodexErr::Fatal("missing restored agent reservation".into())
                    })?;
                    let metadata = self.prepare_restored_agent_metadata_exact(
                        reservation,
                        agent_path.clone(),
                        agent_role.clone(),
                        agent_nickname.clone(),
                    )?;
                    (
                        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                            parent_thread_id,
                            depth,
                            agent_path,
                            agent_nickname,
                            agent_role,
                        }),
                        metadata,
                        true,
                    )
                } else if stored_parent_thread_id.is_some()
                    || resumed_agent_path.is_some()
                    || resumed_agent_role.is_some()
                    || resumed_agent_nickname.is_some()
                {
                    let reservation = reservation.as_mut().ok_or_else(|| {
                        CodexErr::Fatal("missing restored agent reservation".into())
                    })?;
                    let (session_source, metadata) = self.prepare_thread_spawn(
                        reservation,
                        &config,
                        parent_thread_id,
                        depth,
                        agent_path.or(resumed_agent_path),
                        agent_role.or(resumed_agent_role),
                        agent_nickname.or(resumed_agent_nickname),
                    )?;
                    (session_source, metadata, true)
                } else {
                    (persisted_session_source, AgentMetadata::default(), false)
                }
            }
            other => (other, AgentMetadata::default(), false),
        };
        let metadata_replacement = if register_resumed_agent && retained_metadata.is_some() {
            // Runtime unload does not relinquish the counted registration or its
            // submission gate. Replace canonical metadata only at publication.
            Some(
                self.runtime
                    .registry
                    .reserve_agent_metadata_replacement(thread_id, agent_metadata.clone())?,
            )
        } else {
            None
        };
        if resume_uses_v2_residency {
            let developer_instructions_override = if client_mcp_extensions_override.is_some()
                && config.developer_instructions_explicit
            {
                config.developer_instructions.clone()
            } else {
                None
            };
            apply_restored_v2_agent_role(
                &mut config,
                &session_source,
                developer_instructions_override,
            )
            .await?;
            if config.multi_agent_version_override(initial_history.get_multi_agent_version())
                == Some(MultiAgentVersion::Disabled)
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "cannot restore persisted V2 child {thread_id} because its restored role disables agents"
                )));
            }
        }
        if multi_agent_version == MultiAgentVersion::V2
            || (matches!(authority, ResumeAuthority::Recorded)
                && session_source.is_non_root_agent())
            || matches!(
                authority,
                ResumeAuthority::Controlled
                    | ResumeAuthority::Transfer {
                        model_authored: false,
                        ..
                    }
            )
        {
            apply_restored_agent_model(&mut config, stored_model, stored_model_provider)?;
            config.model_reasoning_effort = stored_reasoning_effort;
            config.service_tier = stored_service_tier;
        } else if multi_agent_version == MultiAgentVersion::V1
            && matches!(authority, ResumeAuthority::ModelControlled)
            && session_source.is_non_root_agent()
        {
            // Resume the owned child's model choices without changing the caller's provider
            // or service-tier authority. Explicit resume_agent overrides are applied later.
            config.model = stored_model.or(config.model);
            config.model_reasoning_effort = stored_reasoning_effort;
        }
        let parent_thread_id = session_source
            .parent_thread_id()
            .or_else(|| initial_history.get_resumed_parent_thread_id())
            .or(stored_parent_thread_id);
        // Recorded restoration must agree with its original lineage. Controlled resume
        // already resolved the current graph owner, while Transfer will commit its exact
        // previous-owner CAS before publication. Neither operation rewrites audit ancestry.
        if matches!(authority, ResumeAuthority::Recorded)
            && multi_agent_version == MultiAgentVersion::V2
            && (initial_history
                .get_resumed_parent_thread_id()
                .is_some_and(|id| Some(id) != parent_thread_id)
                || stored_parent_thread_id.is_some_and(|id| Some(id) != parent_thread_id))
        {
            return Err(CodexErr::InvalidRequest(
                "recorded parent ownership is inconsistent".to_string(),
            ));
        }
        let owner = self
            .capture_restoration_owner(
                &state,
                parent_thread_id,
                expected_parent,
                multi_agent_version,
            )
            .await?;
        let parent = &owner.parent;
        let residency_slot = if resume_uses_v2_residency {
            Some(
                self.reserve_v2_residency_slot(&state, &config, &owner.membership, thread_id)
                    .await?,
            )
        } else {
            None
        };
        let notification_source = session_source.clone();
        let inherited_environments = match parent {
            Some(parent) => {
                let captured = parent.session.services.turn_environments.snapshot().await;
                Some(if config.workspace_roots_explicit {
                    explicit_workspace_environments(&config, &captured)?
                } else {
                    captured
                })
            }
            None => None,
        };
        let inherited_exec_policy = match parent {
            Some(parent)
                if matches!(
                    &session_source,
                    SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
                ) =>
            {
                let parent_config = parent.session.get_config().await;
                crate::exec_policy::child_uses_parent_exec_policy(&parent_config, &config)
                    .then(|| Arc::clone(&parent.session.services.exec_policy))
            }
            Some(_) | None => None,
        };
        let client_mcp_extensions_override = client_mcp_extensions_override
            .or_else(|| parent.as_ref().map(|parent| parent.client_mcp_extensions()));
        let inherited_instructions = match parent {
            Some(parent) => Some(parent.session.inherited_instructions().await),
            None => None,
        };

        let resumed_thread = state
            .resume_thread_with_history_with_source(ResumeThreadWithHistoryOptions {
                request_country: match parent {
                    Some(parent) => parent.config_snapshot().await.request_country,
                    None => Default::default(),
                },
                prompt_cache_key: None,
                registration: crate::thread_manager::ThreadRegistrationMode::Deferred,
                ownership_override: (!matches!(authority, ResumeAuthority::Recorded)
                    && session_source.is_non_root_agent())
                .then_some(crate::session::AgentSessionOwnershipOverride {
                    session_id: self.session_id(),
                }),
                config: config.clone(),
                initial_history,
                agent_control: self.clone(),
                session_source,
                parent_thread_id,
                environment_selections: None,
                inherited_environments,
                inherited_instructions,
                inherited_exec_policy,
                client_mcp_extensions_override,
                required_session_id: Some(history_session_id),
            })
            .await?;
        if resumed_thread.runtime_origin == crate::thread_manager::ThreadRuntimeOrigin::Existing {
            // Failure cleanup below owns only a runtime allocated by this restoration.
            // Never tear down an independently admitted runtime if that contract changes.
            return Err(CodexErr::Fatal(
                "deferred agent restoration adopted an existing runtime".to_string(),
            ));
        }
        let validation = if multi_agent_version == MultiAgentVersion::V2 {
            self.validate_loaded_v2_agent(&resumed_thread.thread, Some(&notification_source))
                .and_then(|_| {
                    self.validate_loaded_rollout_path(
                        &resumed_thread.thread,
                        expected_rollout_path.as_deref(),
                    )
                })
        } else {
            Ok(())
        };
        if let Err(error) = validation {
            return Err(self
                .cleanup_unpublished_restoration(&resumed_thread.thread, error)
                .await);
        }
        let mut agent_metadata = agent_metadata;
        agent_metadata.agent_id = Some(resumed_thread.thread_id);
        let registration_metadata = agent_metadata.clone();
        let transferred_descendants = match &authority {
            ResumeAuthority::Transfer { descendants, .. } => descendants.clone(),
            ResumeAuthority::Recorded
            | ResumeAuthority::ModelControlled
            | ResumeAuthority::Controlled => Vec::new(),
        };
        let persistence = match authority {
            ResumeAuthority::Recorded
            | ResumeAuthority::ModelControlled
            | ResumeAuthority::Controlled => {
                self.current_agent_alias(thread_id).await.map(|alias| {
                    super::aliases::PersistedAgentSpawn {
                        graph_published: alias.is_some(),
                        alias,
                        transfer: None,
                    }
                })
            }
            transfer @ ResumeAuthority::Transfer { .. } => {
                self.persist_thread_spawn_for_source(
                    resumed_thread.thread.config_snapshot().await.ephemeral,
                    thread_id,
                    Some(&notification_source),
                    transfer.persistence(),
                )
                .await
            }
        };
        let persisted = match persistence {
            Ok(persisted) => persisted,
            Err(error) => {
                return Err(self
                    .cleanup_unpublished_restoration(&resumed_thread.thread, error)
                    .await);
            }
        };
        if matches!(
            persisted.transfer,
            Some(codex_agent_graph_store::AgentAliasTransfer::Transferred { .. })
        ) {
            // Revoke future old-owner observations before publishing the new runtime.
            // Accepted exact-instance receipts retain their independent capability.
            for id in std::iter::once(thread_id).chain(transferred_descendants) {
                state.advance_agent_lifecycle_generation(id);
            }
        }
        if let Err(error) = self
            .publish_restored_agent(
                &resumed_thread.thread,
                parent.as_ref(),
                /*is_resumed_thread*/ true,
                Some(created_at),
                || {
                    if let Some(replacement) = metadata_replacement {
                        replacement.commit()?;
                    } else if register_resumed_agent {
                        let reservation = reservation.ok_or_else(|| {
                            CodexErr::Fatal("missing restored agent reservation".into())
                        })?;
                        if !reservation.commit_if_absent(registration_metadata) {
                            return Err(CodexErr::InvalidRequest(
                                "restored agent registration changed while loading".to_string(),
                            ));
                        }
                    }
                    Ok(())
                },
            )
            .await
        {
            let error = self
                .cleanup_unpublished_restoration(&resumed_thread.thread, error)
                .await;
            if matches!(
                persisted.transfer,
                Some(codex_agent_graph_store::AgentAliasTransfer::Transferred { .. })
            ) {
                return Ok(RestoredAgent {
                    thread: resumed_thread.thread,
                    version: multi_agent_version,
                    persisted,
                    post_commit_warning: Some(format!(
                        "ownership transferred, but runtime publication failed: {error}"
                    )),
                });
            }
            return Err(error);
        }
        if let Some(residency_slot) = residency_slot {
            residency_slot.commit();
        }
        if multi_agent_version != MultiAgentVersion::V2
            && state
                .agent_graph_store()
                .is_some_and(|graph| !graph.supports_agent_aliases())
        {
            self.persist_thread_spawn_for_source(
                resumed_thread.thread.config_snapshot().await.ephemeral,
                thread_id,
                Some(&notification_source),
                super::aliases::ThreadSpawnPersistence::Resume,
            )
            .await?;
        }
        Ok(RestoredAgent {
            thread: resumed_thread.thread,
            version: multi_agent_version,
            persisted,
            post_commit_warning: None,
        })
    }
}

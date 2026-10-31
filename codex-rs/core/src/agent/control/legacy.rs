use super::*;
use crate::agent::api::AgentInfo;
use crate::codex_thread::CodexThread;
use codex_protocol::error::CodexErrorDetails;
use codex_thread_store::PersistContext;
use codex_thread_store::ThreadStoreError;
use std::collections::HashSet;

impl LocalAgentControl {
    /// Release runtime slots after durable removal, including retained cold descendants.
    pub(crate) fn forget_unloaded_agent_registrations(
        &self,
        thread_ids: impl IntoIterator<Item = ThreadId>,
    ) {
        for thread_id in thread_ids {
            self.runtime.forget_v2_residency(thread_id);
            self.runtime.registry.release_spawned_thread(thread_id);
        }
    }

    /// Remove only the runtime whose durable unload has acknowledged writer release.
    pub(crate) async fn remove_durably_unloaded_instance(
        &self,
        thread: &Arc<CodexThread>,
    ) -> CodexResult<bool> {
        let state = self.runtime.upgrade()?;
        let thread_id = thread.session.thread_id();
        if !thread.io.durable_shutdown_succeeded() {
            return Err(CodexErr::InvalidRequest(
                "durable unload has not acknowledged writer release".to_string(),
            ));
        }
        let removed = state
            .remove_thread_with_authority(
                &thread_id,
                thread,
                crate::thread_manager::ThreadRemovalAuthority::DurableUnload,
                || {
                    self.forget_unloaded_agent_registrations([thread_id]);
                },
            )
            .await;
        Ok(removed.is_some())
    }

    /// Retire an exact runtime while serializing against explicit restoration.
    #[cfg(test)]
    async fn shutdown_owned_live_agent(&self, agent_id: ThreadId) -> CodexResult<String> {
        let control = self.clone();
        tokio::spawn(async move {
            let state = control.runtime.upgrade()?;
            let lock = state.v2_spawn_resume_lock(agent_id);
            let _guard = lock.lock_owned().await;
            control.shutdown_live_agent_unlocked(agent_id).await
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("agent shutdown worker failed: {error}")))?
    }

    #[cfg(test)]
    pub(crate) async fn shutdown_live_agent(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(agent_id).await?;
        thread
            .session
            .services
            .local_agent_runtime
            .control(thread.session.session_id())
            .shutdown_owned_live_agent(agent_id)
            .await
    }

    async fn shutdown_live_agent_unlocked(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let thread = match state.get_thread(agent_id).await {
            Ok(thread)
                if !thread.session_source().is_internal()
                    && thread.session.session_id() == self.session_id() =>
            {
                thread
            }
            Ok(_) => return Err(CodexErr::ThreadNotFound(agent_id)),
            Err(error) => {
                state
                    .run_if_thread_absent(agent_id, || {
                        self.release_agent_registration(agent_id);
                    })
                    .await;
                return Err(error);
            }
        };
        thread.ensure_not_unloading()?;
        thread
            .session
            .ensure_rollout_materialized(PersistContext::Standard)
            .await;
        // Flush failure must not release this runtime's writer or lifecycle ownership early.
        let flush = if let Some(live_thread) = thread.session.live_thread() {
            match live_thread.flush().await {
                Err(ThreadStoreError::ThreadNotFound { thread_id })
                    if thread_id == agent_id
                        && (matches!(
                            live_thread.local_rollout_path().await,
                            Err(ThreadStoreError::ThreadNotFound { .. })
                        ) || !thread.is_running()) =>
                {
                    Ok(())
                }
                result => result,
            }
        } else {
            Ok(())
        };
        let submission_id = if matches!(thread.agent_status().await, AgentStatus::Shutdown) {
            String::new()
        } else {
            match state
                .send_pinned_op(
                    &thread,
                    Op::Shutdown {},
                    /*parent_turn_id*/ None,
                    /*root_turn_id*/ None,
                    /*residency_guard*/ None,
                    /*message_delivery*/ None,
                )
                .await
            {
                Ok(submission_id) => submission_id,
                Err(error) if matches!(error.details(), CodexErrorDetails::InternalAgentDied) => {
                    String::new()
                }
                Err(error) => return Err(error),
            }
        };
        thread.wait_until_terminated().await;
        state
            .remove_thread_if_matches_with(&agent_id, &thread, || {
                self.release_agent_registration(agent_id);
            })
            .await;
        flush.map_err(std::io::Error::other)?;
        Ok(submission_id)
    }

    fn release_agent_registration(&self, agent_id: ThreadId) {
        self.runtime.forget_v2_residency(agent_id);
        self.runtime.registry.release_spawned_thread(agent_id);
        self.runtime.mailboxes.remove(agent_id);
    }

    /// Persist explicit closure and retire the live subtree, returning the pre-close snapshot.
    #[cfg(test)]
    pub(crate) async fn close_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let membership = self.runtime.admit_start()?;
        let control = self.clone();
        tokio::spawn(async move {
            let _membership = membership;
            control
                .close_agent_serialized(agent_id)
                .await
                .map(|(snapshot, _)| snapshot)
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("agent close worker failed: {error}")))?
    }

    pub(crate) async fn close_agent_with_status(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<ClosedAgent> {
        self.close_agent_with_snapshot(agent_id)
            .await
            .map(|(_, closed)| closed)
    }

    pub(crate) async fn close_agent_with_snapshot(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<(AgentInfo, ClosedAgent)> {
        let membership = self.runtime.admit_start()?;
        let control = self.clone();
        tokio::spawn(async move {
            let _membership = membership;
            control.close_agent_serialized(agent_id).await
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("agent close worker failed: {error}")))?
    }

    async fn close_agent_serialized(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<(AgentInfo, ClosedAgent)> {
        let state = self.runtime.upgrade()?;
        let lock = state.v2_spawn_resume_lock(agent_id);
        let _guard = lock.lock_owned().await;
        state.ensure_membership_mutation_allowed(agent_id).await?;
        let closed = match state.get_thread(agent_id).await {
            Ok(thread) => {
                let (snapshot, _) = thread.session.subscribe_agent_responses();
                let previous_status = snapshot.status.clone();
                let previous_turn_id = if snapshot.active_turn_id.is_none() {
                    snapshot
                        .last_terminal
                        .filter(|(_, outcome)| outcome.status == previous_status)
                        .map(|(turn_id, _)| turn_id)
                } else {
                    None
                };
                ClosedAgent {
                    previous_status,
                    previous_presentation: Some(thread.session.presentation_id()),
                    previous_turn_id,
                }
            }
            Err(_) => ClosedAgent {
                previous_status: AgentStatus::NotFound,
                previous_presentation: None,
                previous_turn_id: None,
            },
        };
        let fence = state.restoration_fence(agent_id);
        let metadata = self.get_agent_metadata(agent_id);
        let known_agent = fence.is_some()
            || metadata.is_some()
            || self.current_agent_alias(agent_id).await?.is_some();
        let snapshot = match state.get_thread(agent_id).await {
            Ok(thread)
                if !thread.session_source().is_internal()
                    && thread.session.session_id() == self.session_id() =>
            {
                AgentInfo::Loaded {
                    agent: LiveAgent {
                        thread_id: agent_id,
                        metadata: metadata.unwrap_or_default(),
                        status: thread.agent_status().await,
                    },
                    config: Box::new(thread.config_snapshot().await),
                }
            }
            Ok(_) => return Err(CodexErr::ThreadNotFound(agent_id)),
            Err(error)
                if known_agent
                    && matches!(error.details(), CodexErrorDetails::ThreadNotFound(_)) =>
            {
                AgentInfo::Unloaded(metadata.unwrap_or_default())
            }
            Err(error) => return Err(error),
        };
        // Child publication takes its direct parent's lifecycle gate. Retain every
        // discovered descendant gate and re-snapshot until subtree membership is stable.
        let mut descendants = Vec::new();
        let mut locked = HashSet::from([agent_id]);
        let mut descendant_guards = Vec::new();
        loop {
            let mut added = false;
            for child_id in self.runtime.live_thread_spawn_descendants(agent_id).await? {
                if locked.insert(child_id) {
                    descendant_guards.push(state.agent_lifecycle_lock(child_id).lock_owned().await);
                    descendants.push(child_id);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        for id in &descendants {
            state.ensure_membership_mutation_allowed(*id).await?;
        }
        if fence.is_none() {
            if known_agent {
                self.require_current_agent_ownership(agent_id).await?;
            }
            // Failure before this barrier must not close the alias or revoke future
            // observations for a subtree whose durable history could not be flushed.
            for id in std::iter::once(agent_id).chain(descendants.iter().copied()) {
                if let Ok(thread) = state.get_thread(id).await {
                    thread
                        .session
                        .ensure_rollout_materialized(PersistContext::Standard)
                        .await;
                    thread.session.flush_rollout().await?;
                }
            }
        }
        let _source_admissions = state
            .agent_turn_queue
            .acquire_source_admissions(locked.iter().copied())
            .await;
        let closed_thread_ids = std::iter::once(agent_id)
            .chain(descendants.iter().copied())
            .collect::<Vec<_>>();
        let authority_revoked = if let Some(fence) = &fence {
            state
                .close_fenced_restoration_edge(fence, &closed_thread_ids)
                .await?
        } else {
            let persistent = match &snapshot {
                AgentInfo::Loaded { config, .. } => !config.ephemeral,
                AgentInfo::Unloaded(_) => true,
            };
            if persistent {
                self.persist_agent_closed_for_subtree(agent_id, &closed_thread_ids)
                    .await?
            } else {
                false
            }
        };
        if authority_revoked
            && let Err(error) = state
                .supersede_mailbox_final_subscriptions_for_threads(closed_thread_ids.clone())
                .await
        {
            warn!(
                %error,
                thread_id = %agent_id,
                "mailbox cleanup after close failed; committed graph epochs fence old intents"
            );
        }
        // An explicit close revokes future live recovery across every observer control.
        // Accepted exact-session deliveries are drained independently; their receipts are
        // never moved to a later runtime with the same rollout UUID.
        for closed_id in closed_thread_ids {
            let thread = state.get_thread(closed_id).await.ok();
            // Re-closing an absent closed alias must not invalidate fresh current-epoch
            // opportunities. A still-live exact runtime is independently retired below.
            if authority_revoked || thread.is_some() {
                state.advance_agent_lifecycle_generation(closed_id);
            }
            if let Some(thread) = thread {
                self.revoke_response_observations_for_child(thread.session.presentation_id());
            }
        }
        // Delivery/shutdown draining must not hold the admission lock needed by accepted work.
        state
            .agent_turn_queue
            .cancel_for_threads(locked.iter().copied());
        let result = self.shutdown_live_agent_unlocked(agent_id).await;
        for child_id in descendants {
            match Box::pin(self.shutdown_live_agent_unlocked(child_id)).await {
                Err(error)
                    if !matches!(
                        error.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) =>
                {
                    return Err(error);
                }
                Ok(_) | Err(_) => {}
            }
        }
        let result = match result {
            Err(error)
                if known_agent
                    && matches!(
                        error.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) =>
            {
                Ok(snapshot)
            }
            result => result.map(|_| snapshot),
        };
        if result.is_ok()
            && let Some(fence) = &fence
        {
            state.clear_restoration_fence(fence);
        }
        result.map(|submission| (submission, closed))
    }

    /// Shut down `agent_id` and any live descendants reachable from the in-memory spawn tree.
    #[cfg(test)]
    pub(crate) async fn shutdown_agent_tree(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(agent_id).await?;
        let owner = thread
            .session
            .services
            .local_agent_runtime
            .control(thread.session.session_id());
        let descendant_ids = owner
            .runtime
            .live_thread_spawn_descendants(agent_id)
            .await?;
        let result = owner.shutdown_owned_live_agent(agent_id).await;
        owner.shutdown_descendants(descendant_ids).await?;
        result
    }

    #[cfg(test)]
    pub(super) async fn shutdown_descendants(&self, ids: Vec<ThreadId>) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        for descendant_id in ids {
            match state.threads.read().await.get(&descendant_id) {
                Some(thread)
                    if !thread.session_source().is_internal()
                        && thread.session.session_id() == self.session_id() => {}
                Some(_) => continue,
                None => {
                    // The app-server may have unloaded this runtime. Drop its slot in this tree.
                    self.release_agent_registration(descendant_id);
                    continue;
                }
            };
            match Box::pin(self.shutdown_owned_live_agent(descendant_id)).await {
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

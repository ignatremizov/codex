use super::*;
use crate::agent::control::AgentTerminalPresentation;
use crate::agent::control::CompletionParentAdoption;
use crate::agent::control::CompletionParentBinding;
use crate::agent::control::LocalAgentControl;
use crate::agent::control::PreparedRootCompletionAudit;
use crate::agent::control::TerminalPresentationDelivery;
use crate::agent::control::TerminalPresentationOutcome;
use crate::codex_thread::CodexThread;

pub(super) enum TurnEventOrigin {
    Active,
    FinishingTask,
}

fn terminal_outcome(event: &EventMsg) -> Option<TerminalPresentationOutcome> {
    if let EventMsg::Error(error) = event {
        return agent_status_from_event(event).map(|status| TerminalPresentationOutcome {
            status,
            error_info: error.codex_error_info.clone(),
        });
    }
    if let EventMsg::TurnAborted(event) = event
        && event.reason == TurnAbortReason::Interrupted
        && let Some(error) = &event.error
        && error.codex_error_info == Some(CodexErrorInfo::TooManyDenials)
    {
        return Some(TerminalPresentationOutcome {
            status: AgentStatus::Errored(error.message.clone()),
            error_info: error.codex_error_info.clone(),
        });
    }
    agent_status_from_event(event).map(Into::into)
}

impl Session {
    pub(super) fn publish_agent_status_from_event(&self, envelope: &Event) {
        let event = &envelope.msg;
        let status = agent_status_from_event(event);
        let _terminal_guard = self
            .terminal_publication_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .thread_removal_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let response_turn_id = match event {
            EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
            EventMsg::TurnComplete(event) => Some(event.turn_id.clone()),
            EventMsg::TurnAborted(event) => event.turn_id.clone(),
            EventMsg::Error(_) if status.as_ref().is_some_and(is_final) => {
                let state = self
                    .response_observation_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.live_turn_id.as_deref() == Some(envelope.id.as_str())
                    || state.terminal_outcomes.contains_key(&envelope.id))
                .then(|| envelope.id.clone())
            }
            EventMsg::ShutdownComplete if status.as_ref().is_some_and(is_final) => self
                .response_observation_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_turn_id
                .clone(),
            _ => None,
        };
        let event_turn_id = response_turn_id.as_deref();
        if let Some(turn_id) = event_turn_id
            && let Some(status) = status.as_ref().filter(|status| is_final(status))
        {
            let outcome = terminal_outcome(event).unwrap_or_else(|| status.clone().into());
            self.record_agent_response_terminal_observers(turn_id, outcome);
            if matches!(event, EventMsg::Error(_) | EventMsg::ShutdownComplete) {
                self.publish_agent_response_terminal(turn_id.to_string(), status.clone());
            }
        }
        self.publish_agent_response_event(event);
        let Some(status) = status else { return };
        if let EventMsg::TurnStarted(event) = event {
            self.completion_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_turn_id = Some(event.turn_id.clone());
        }
        let current_status = self.agent_status.borrow().clone();
        let publish_status = event_turn_id
            .is_none_or(|turn_id| self.response_turn_can_publish_agent_status(turn_id));
        if publish_status && matches!(&status, AgentStatus::Running) {
            self.terminal_presentation_recorded
                .store(false, std::sync::atomic::Ordering::Release);
        }
        if publish_status && (matches!(&status, AgentStatus::Running) || !is_final(&current_status))
        {
            self.replace_agent_status_locked(status);
        }
        if matches!(
            event,
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) | EventMsg::ShutdownComplete
        ) || agent_status_from_event(event)
            .as_ref()
            .is_some_and(is_final)
        {
            let mut parent = self
                .completion_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if event_turn_id.is_none_or(|turn_id| parent.live_turn_id.as_deref() == Some(turn_id)) {
                parent.live_turn_id = None;
            }
        }
    }

    pub(crate) fn adopt_v1_completion_parent(
        &self,
        owner: LocalAgentControl,
        parent: &Arc<CodexThread>,
    ) -> CodexResult<(
        CompletionParentAdoption,
        Option<crate::agent::control::CompletionWatcherRegistration>,
    )> {
        let _terminal_guard = self
            .terminal_publication_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_history_publication()?;
        parent.session.check_history_publication()?;
        parent.session.submission_admission.check_ready()?;
        let _adoption_admission = parent
            .session
            .submission_admission
            .try_accept_completion_delivery()
            .ok_or_else(|| CodexErr::InvalidRequest("completion parent is closing".to_string()))?;
        let mut state = self
            .completion_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(binding) = &state.binding {
            let original = binding.parent.upgrade().ok_or_else(|| {
                CodexErr::InvalidRequest("original completion parent is no longer live".to_string())
            })?;
            original.session.check_history_publication()?;
            original.session.submission_admission.check_ready()?;
            let _original_admission = original
                .session
                .submission_admission
                .try_accept_completion_delivery()
                .ok_or_else(|| {
                    CodexErr::InvalidRequest("original completion parent is closing".to_string())
                })?;
            return Ok((
                if Arc::ptr_eq(&original, parent) {
                    CompletionParentAdoption::AlreadyBoundToCaller
                } else {
                    CompletionParentAdoption::OriginalParentPreserved
                },
                None,
            ));
        }
        if self.spawn_parent_thread_id.is_some() {
            return Err(CodexErr::InvalidRequest(
                "native child completion ownership must be restored through its original parent"
                    .to_string(),
            ));
        }
        let registration = owner
            .register_completion_watcher_with_parent(
                self.presentation_id(),
                parent,
                &self.thread_id.to_string(),
            )
            .ok_or_else(|| {
                CodexErr::InvalidRequest(
                    "completion ownership already exists outside the adoption binding".to_string(),
                )
            })?;
        state.binding = Some(CompletionParentBinding {
            owner,
            parent: Arc::downgrade(parent),
        });
        Ok((CompletionParentAdoption::Adopted, Some(registration)))
    }

    /// Called under terminal_publication_lock. A cold status is never a live turn token.
    pub(super) fn capture_adopted_terminal_locked(&self, outcome: TerminalPresentationOutcome) {
        let response_turn_id = self
            .completion_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_turn_id
            .clone();
        if let Some(turn_id) = response_turn_id {
            self.record_agent_response_terminal_observers(&turn_id, outcome.clone());
        }
        if self.spawn_parent_thread_id.is_some()
            || !self
                .terminal_presentation_armed
                .load(std::sync::atomic::Ordering::Acquire)
            || is_final(&self.agent_status.borrow())
            || self
                .terminal_presentation_recorded
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let mut state = self
            .completion_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(turn_id) = state.live_turn_id.as_deref() else {
            return;
        };
        let Some(binding) = &state.binding else {
            return;
        };
        let Some(parent) = binding.parent.upgrade() else {
            return;
        };
        let published_status = if outcome.error_info == Some(CodexErrorInfo::TooManyDenials) {
            AgentStatus::Interrupted
        } else {
            outcome.status.clone()
        };
        let publish_status = self.response_turn_can_publish_agent_status(turn_id);
        let _ = binding.owner.record_agent_terminal_presentation(
            parent.session.presentation_id(),
            self.presentation_id(),
            turn_id,
            outcome,
            TerminalPresentationDelivery::Watcher,
            || {
                if publish_status {
                    self.terminal_presentation_recorded
                        .store(true, std::sync::atomic::Ordering::Release);
                    self.replace_agent_status_locked(published_status);
                }
            },
        );
        state.live_turn_id = None;
    }

    fn record_sub_agent_terminal_presentation(
        &self,
        parent_thread_id: codex_protocol::ThreadId,
        turn_id: &str,
        outcome: TerminalPresentationOutcome,
        delivery: TerminalPresentationDelivery,
        on_recorded: impl FnOnce(),
    ) -> Option<AgentTerminalPresentation> {
        if matches!(&outcome.status, AgentStatus::Shutdown)
            && self.services.local_agent_runtime.shutdown.is_cancelled()
        {
            return None;
        }
        if !self
            .terminal_presentation_armed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let _terminal_guard = self
            .terminal_publication_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_status = self.agent_status.borrow().clone();
        self.record_agent_response_terminal_observers(turn_id, outcome.clone());
        if is_final(&current_status)
            || self
                .terminal_presentation_recorded
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let child = self.presentation_id();
        let parent = self
            .services
            .local_agent_runtime
            .control(self.session_id())
            .completion_parent_for_child(child, parent_thread_id)?;
        let published_status = if outcome.error_info == Some(CodexErrorInfo::TooManyDenials) {
            AgentStatus::Interrupted
        } else {
            outcome.status.clone()
        };
        let publish_status = self.response_turn_can_publish_agent_status(turn_id);
        self.services
            .local_agent_runtime
            .control(self.session_id())
            .record_agent_terminal_presentation(parent, child, turn_id, outcome, delivery, || {
                on_recorded();
                if publish_status {
                    self.terminal_presentation_recorded
                        .store(true, std::sync::atomic::Ordering::Release);
                    self.replace_agent_status_locked(published_status);
                }
            })
    }

    /// Claims the current terminal before an evicted parent's writer is queued for recovery.
    pub(crate) fn claim_evicted_parent_completion(
        &self,
        turn_id: &str,
        outcome: &TerminalPresentationOutcome,
    ) -> bool {
        use std::sync::atomic::Ordering;

        let _terminal_guard = self
            .terminal_publication_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.terminal_presentation_armed.load(Ordering::Acquire)
            || self.terminal_presentation_recorded.load(Ordering::Acquire)
            || is_final(&self.agent_status.borrow())
            || self
                .completion_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_turn_id
                .as_deref()
                != Some(turn_id)
        {
            return false;
        }
        self.record_agent_response_terminal_observers(turn_id, outcome.clone());
        self.terminal_presentation_recorded
            .store(true, Ordering::Release);
        true
    }

    pub(super) async fn prepare_sub_agent_terminal_presentation(
        &self,
        turn_context: &TurnContext,
        event: &EventMsg,
        origin: TurnEventOrigin,
    ) -> Option<AgentTerminalPresentation> {
        if turn_context.multi_agent_version == MultiAgentVersion::V1
            && let Some(outcome) =
                terminal_outcome(event).filter(|outcome| is_final(&outcome.status))
            && self
                .terminal_presentation_armed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            let prepared: Option<PreparedRootCompletionAudit> = match self
                .services
                .local_agent_runtime
                .control(self.session_id())
                .prepare_root_completion_audit(self.presentation_id(), &turn_context.sub_id)
                .await
            {
                Ok(prepared) => prepared,
                Err(error) => {
                    tracing::debug!(%error, "root conclusion audit is unavailable");
                    None
                }
            };
            if let Some(prepared) = prepared {
                let _terminal = self
                    .terminal_publication_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Only an authored live turn can produce oversight. Received presentations,
                // cold statuses and repeated teardown events do not arm this path.
                let authored = self
                    .response_observation_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .live_turn_id
                    .as_deref()
                    == Some(turn_context.sub_id.as_str());
                if authored
                    && !self
                        .thread_removal_started
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    let _ = self
                        .services
                        .local_agent_runtime
                        .control(self.session_id())
                        .record_root_completion_audit(
                            prepared,
                            self.presentation_id(),
                            &turn_context.sub_id,
                            outcome,
                        );
                }
            }
        }
        if self.spawn_parent_thread_id.is_none() {
            if let Some(outcome) =
                terminal_outcome(event).filter(|outcome| is_final(&outcome.status))
            {
                let _terminal_guard = self
                    .terminal_publication_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Only a real TurnStarted in this runtime arms adoption. The current
                // TurnContext confirms its identity, rather than inventing a turn on resume.
                let matches_turn = self
                    .completion_parent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .live_turn_id
                    .as_deref()
                    == Some(turn_context.sub_id.as_str());
                if matches_turn {
                    self.capture_adopted_terminal_locked(outcome);
                }
            }
            return None;
        }
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            agent_path,
            ..
        }) = &turn_context.session_source
        else {
            return None;
        };
        let native_result =
            turn_context.multi_agent_version.uses_v2_runtime() && agent_path.is_some();
        let delivery = match event {
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) if native_result => {
                TerminalPresentationDelivery::Direct
            }
            EventMsg::Error(error)
                if native_result
                    && error.affects_turn_status()
                    && matches!(origin, TurnEventOrigin::FinishingTask) =>
            {
                // Only an error owned by the finishing task can stand in for its terminal.
                // A running task may still be selected for suspension and replay.
                TerminalPresentationDelivery::TurnErrorWatcher
            }
            _ => TerminalPresentationDelivery::Watcher,
        };
        let outcome = if delivery == TerminalPresentationDelivery::Direct {
            turn_context
                .terminal_error
                .lock()
                .await
                .as_ref()
                .map(|error| TerminalPresentationOutcome {
                    status: AgentStatus::Errored(error.message.clone()),
                    error_info: error.codex_error_info.clone(),
                })
                .or_else(|| terminal_outcome(event))?
        } else {
            terminal_outcome(event)?
        };
        // A V3 worker reports successful results explicitly with the task-board tool.
        if !is_final(&outcome.status)
            || (turn_context.multi_agent_version == MultiAgentVersion::V3
                && matches!(&outcome.status, AgentStatus::Completed(_)))
        {
            return None;
        }
        let mut recorded = false;
        let terminal = self.record_sub_agent_terminal_presentation(
            *parent_thread_id,
            &turn_context.sub_id,
            outcome.clone(),
            delivery,
            || recorded = true,
        );
        if !recorded
            && delivery.can_handoff_evicted_parent()
            && let Some(child_path) = agent_path
            && self
                .services
                .local_agent_runtime
                .suspension_root()
                .is_some()
        {
            // Check eviction after trying the live admission. A parent can start eviction
            // between an earlier residency read and its completion admission closing.
            self.services
                .local_agent_runtime
                .control(self.session_id())
                .preserve_evicted_parent_completion(
                    *parent_thread_id,
                    self.presentation_id(),
                    child_path,
                    &turn_context.sub_id,
                    &outcome,
                )
                .await;
        }
        terminal
    }

    pub(super) fn prepare_raw_sub_agent_terminal_presentation(&self, event: &Event) {
        let Some(outcome) =
            terminal_outcome(&event.msg).filter(|outcome| is_final(&outcome.status))
        else {
            return;
        };
        if self.multi_agent_version() == Some(MultiAgentVersion::V3)
            && matches!(&outcome.status, AgentStatus::Completed(_))
        {
            return;
        }
        let Some(parent_thread_id) = self.spawn_parent_thread_id else {
            let _terminal_guard = self
                .terminal_publication_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let matches_turn = self
                .completion_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_turn_id
                .as_ref()
                .is_some_and(|turn_id| {
                    *turn_id == event.id || matches!(&event.msg, EventMsg::ShutdownComplete)
                });
            if matches_turn {
                self.capture_adopted_terminal_locked(outcome);
            }
            return;
        };
        let turn_id = match &event.msg {
            EventMsg::TurnComplete(event) => Some(event.turn_id.clone()),
            EventMsg::TurnAborted(event) => event.turn_id.clone(),
            EventMsg::Error(_) => {
                let state = self
                    .response_observation_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.live_turn_id.as_deref() == Some(event.id.as_str())
                    || state.terminal_outcomes.contains_key(&event.id))
                .then(|| event.id.clone())
            }
            _ => self
                .completion_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .live_turn_id
                .clone(),
        };
        let Some(turn_id) = turn_id else { return };
        let _ = self.record_sub_agent_terminal_presentation(
            parent_thread_id,
            &turn_id,
            outcome,
            TerminalPresentationDelivery::Watcher,
            || {},
        );
    }
}

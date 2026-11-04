//! Emits completion activity and retains the exact parent runtime through publication.

use super::LocalAgentControl;
use super::SessionPresentationId;
use super::TerminalPresentationOutcome;
use crate::PendingAgentMessage;
use crate::agent::api::AgentTurnOutcome;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::agent_communication::MessageDelivery;
use crate::session_prefix::format_guardian_interruption_message;
use crate::session_prefix::format_inter_agent_completion_message;
use crate::thread_manager::AgentTreeShutdownFailure;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_protocol::protocol::SubAgentSource;
use codex_rollout_trace::AgentResultTracePayload;
use codex_rollout_trace::ThreadTraceContext;
use std::sync::atomic::Ordering;
use tracing::debug;

fn terminal_result_communication(
    child_path: &AgentPath,
    status: &AgentStatus,
    error_info: Option<&CodexErrorInfo>,
    context_id: ResponseItemId,
) -> Option<InterAgentCommunication> {
    let (parent, _) = child_path.as_str().rsplit_once('/')?;
    let parent_path = AgentPath::try_from(parent).ok()?;
    let message = match (status, error_info) {
        (AgentStatus::Errored(error), Some(CodexErrorInfo::TooManyDenials)) => {
            format_guardian_interruption_message(parent_path.clone(), child_path.clone(), error)
        }
        _ => {
            format_inter_agent_completion_message(parent_path.clone(), child_path.clone(), status)?
        }
    };
    let mut communication = InterAgentCommunication::new(
        child_path.clone(),
        parent_path,
        Vec::new(),
        message,
        /*trigger_turn*/ false,
    );
    communication.id = Some(context_id);
    Some(communication)
}

impl LocalAgentControl {
    /// During graceful suspension, queue the result for the exact parent's handoff
    /// writer if that parent is being evicted or has already left residency.
    pub(crate) async fn preserve_evicted_parent_completion(
        &self,
        parent_thread_id: ThreadId,
        child: SessionPresentationId,
        child_path: &AgentPath,
        turn_id: &str,
        outcome: &TerminalPresentationOutcome,
    ) {
        let Some(parent) = self.captured_completion_parent(child, parent_thread_id) else {
            return;
        };
        let Ok(manager) = self.runtime.upgrade() else {
            return;
        };
        let threads = manager.threads.read().await;
        let owns_eviction = match threads.get(&parent.thread_id) {
            Some(runtime) => {
                runtime.session.presentation_id() == parent
                    && runtime.residency_eviction_started.load(Ordering::Acquire)
            }
            None => self
                .runtime
                .registry
                .is_evicted_instance(parent.thread_id, parent.instance_id),
        };
        // Keep the map through queue admission. Waiting for eviction here could
        // deadlock with a parent that is waiting for its children to shut down.
        if !owns_eviction {
            return;
        }
        let Some(child_thread) = threads
            .get(&child.thread_id)
            .filter(|thread| thread.session.presentation_id() == child)
        else {
            return;
        };
        let Some(communication) = terminal_result_communication(
            child_path,
            &outcome.status,
            outcome.error_info.as_ref(),
            ResponseItemId::new("amsg"),
        ) else {
            return;
        };
        if !child_thread
            .session
            .claim_evicted_parent_completion(turn_id, outcome)
        {
            return;
        }
        let context = AgentCommunicationContext {
            kind: AgentCommunicationKind::Result,
            sender_thread_id: child.thread_id,
            source_tool_call_id: None,
        };
        let trace = &child_thread.session.services.rollout_thread_trace;
        let trace_message = trace.is_enabled().then(|| communication.content.clone());
        let delivery = MessageDelivery::publish(
            &context,
            manager.extensions.message_lifecycle_contributors(),
            Some(&self.runtime.unconfirmed_results),
        );
        if self
            .runtime
            .mailboxes
            .enqueue(
                parent.thread_id,
                Some(uuid::Uuid::now_v7().to_string()),
                vec![PendingAgentMessage::new(communication, Some(delivery))],
            )
            .is_err()
        {
            self.runtime
                .record_shutdown_failure(AgentTreeShutdownFailure::operation_failed(
                    "save_evicted_parent_results",
                    "queue",
                    Some(parent.thread_id),
                    "mailbox_closed",
                ));
        } else if let Some(message) = trace_message {
            trace.record_agent_result_interaction(
                turn_id,
                parent.thread_id,
                &AgentResultTracePayload {
                    child_agent_path: child_path.as_str(),
                    message: &message,
                    status: &outcome.status,
                },
            );
        }
    }

    /// Reports best-effort initiator activity through the shared controller interface.
    /// Exact-session completion delivery is admitted separately by Session.
    pub(crate) async fn notify_parent_of_terminal_turn(&self, outcome: AgentTurnOutcome) {
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            agent_path: Some(child_agent_path),
            ..
        }) = &outcome.source
        else {
            return;
        };
        let parent_thread_id = *parent_thread_id;
        let status = outcome.status;
        let Some(parent_agent_path) = child_agent_path
            .as_str()
            .rsplit_once('/')
            .and_then(|(parent, _)| AgentPath::try_from(parent).ok())
        else {
            return;
        };

        if matches!(status, AgentStatus::Completed(_))
            && let Some(parent_turn_id) = outcome.parent_turn_id
        {
            let initiating_thread_id = match outcome.initiating_agent_path.as_ref() {
                Some(initiating_agent_path) if initiating_agent_path != &parent_agent_path => {
                    self.runtime.resolve_agent_reference(
                        outcome.thread_id,
                        &outcome.source,
                        initiating_agent_path.as_str(),
                    )
                    .await
                    .inspect_err(|err| {
                        debug!(
                            "failed to resolve completed activity initiator {initiating_agent_path}: {err}"
                        );
                    })
                    .ok()
                }
                _ => Some(parent_thread_id),
            };
            if let Some(initiating_thread_id) = initiating_thread_id
                && let Err(err) = self
                    .emit_sub_agent_activity(
                        initiating_thread_id,
                        parent_turn_id,
                        SubAgentActivityItem {
                            model: None,
                            reasoning_effort: None,
                            id: format!("subagent-completed-{}", outcome.turn_id),
                            kind: SubAgentActivityKind::Completed,
                            agent_thread_id: outcome.thread_id,
                            agent_path: child_agent_path.clone(),
                            prompt: None,
                        },
                    )
                    .await
            {
                debug!(
                    "failed to emit completed activity to initiating thread {initiating_thread_id}: {err}"
                );
            }
        }
    }
}

impl LocalAgentControl {
    pub(crate) fn deliver_terminal_completion(
        &self,
        outcome: AgentTurnOutcome,
        terminal: super::AgentTerminalPresentation,
        reference: &str,
        child_path: Option<AgentPath>,
        trace: &ThreadTraceContext,
    ) {
        let control = self.clone();
        let reference = reference.to_string();
        let trace = trace.clone();
        tokio::spawn(async move {
            if control
                .await_response_observation_event_match(
                    terminal.parent(),
                    terminal.child(),
                    &outcome.turn_id,
                )
                .await
            {
                return;
            }
            control.deliver_native_terminal_completion(
                outcome, terminal, &reference, child_path, &trace,
            );
        });
    }

    fn deliver_native_terminal_completion(
        &self,
        outcome: AgentTurnOutcome,
        terminal: super::AgentTerminalPresentation,
        reference: &str,
        child_path: Option<AgentPath>,
        trace: &ThreadTraceContext,
    ) {
        let Some(parent) = terminal.take_parent_thread() else {
            return;
        };
        let Some(reservation) = terminal.take_accepted_completion_delivery() else {
            return;
        };
        let control = self.clone();
        let reference = reference.to_string();
        let trace = trace.clone();
        tokio::spawn(async move {
            let parent_id = terminal.parent();
            let context_id = terminal.completion_context_response_item_id();
            let native_mail = child_path.is_some();
            let result = async {
                let agent = control
                    .model_visible_agent_identity_for_version(
                        parent
                            .multi_agent_version()
                            .unwrap_or(MultiAgentVersion::V1),
                        outcome.thread_id,
                    )
                    .await?;
                let notification = crate::session_prefix::format_subagent_notification_message(
                    agent,
                    &outcome.status,
                );
                let communication = child_path.as_ref().and_then(|child_path| {
                    terminal_result_communication(
                        child_path,
                        &outcome.status,
                        outcome.error_info.as_ref(),
                        context_id.clone(),
                    )
                });
                let response = match &communication {
                    Some(communication) => communication.to_model_input_item(),
                    None => codex_protocol::models::ResponseItem::Message {
                        id: Some(context_id.clone()),
                        role: "user".to_string(),
                        phase: None,
                        status: None,
                        encrypted_content: None,
                        content: vec![codex_protocol::models::ContentItem::InputText {
                            text: notification.clone(),
                        }],
                        internal_chat_message_metadata_passthrough: None,
                    },
                };
                let delivery = if communication.is_some() {
                    crate::session::CompletionContextDelivery::QueueOnly
                } else {
                    crate::session::CompletionContextDelivery::InstallNow
                };
                let has_mailbox_context = communication.is_some();
                let publication = parent
                    .session
                    .persist_completion_context(response, &reservation, delivery)
                    .await?;
                if publication == crate::session::CompletionContextPublication::AlreadyPublished {
                    control.claim_completion_context_response_item_id(parent_id, &context_id);
                    return Ok(false);
                }
                let trace_message = trace.is_enabled().then(|| {
                    if let Some(communication) = &communication {
                        communication.content.clone()
                    } else {
                        notification
                    }
                });
                if let Some(communication) = communication {
                    parent
                        .session
                        .input_queue
                        .enqueue_mailbox_communication(
                            communication.into(),
                            crate::TurnStartOptions::default(),
                        )
                        .await;
                }
                if !terminal.wait_owns_presentation().await {
                    let presentation = terminal
                        .labeled_presentation(&control, terminal.completion_presentation())
                        .await;
                    parent
                        .session
                        .publish_completion_item(&presentation, &reservation)
                        .await?;
                }
                if let Some(message) = trace_message {
                    trace.record_agent_result_interaction(
                        &outcome.turn_id,
                        parent_id.thread_id,
                        &AgentResultTracePayload {
                            child_agent_path: &reference,
                            message: &message,
                            status: &outcome.status,
                        },
                    );
                }
                if !has_mailbox_context {
                    control.claim_completion_context_response_item_id(parent_id, &context_id);
                }
                Ok::<_, codex_protocol::error::CodexErr>(has_mailbox_context)
            }
            .await;
            if native_mail && let Some(metrics) = codex_otel::global() {
                let _ = metrics.counter(
                    "codex.multi_agent.result_delivery",
                    /*inc*/ 1,
                    &[("outcome", if result.is_ok() { "queued" } else { "failed" })],
                );
            }
            let queued_mail = match result {
                Ok(queued_mail) => queued_mail,
                Err(error) => {
                    parent
                        .session
                        .quarantine_history(format!("completion delivery failed: {error}"));
                    debug!("completion delivery remains unresolved: {error}");
                    control.claim_completion_context_response_item_id(parent_id, &context_id);
                    false
                }
            };
            drop(reservation);
            // Native completion mail bypasses the submission handler. Once publication
            // releases its delivery lease, apply the same idle-wake policy as ordinary mail.
            if queued_mail
                && !parent.session.submission_admission.completion_is_closing()
                && (parent.session.enabled(Feature::WakeOnAgentMessages)
                    || parent.session.has_outstanding_durable_sleep())
            {
                parent.session.maybe_start_turn_for_pending_work().await;
            }
        });
    }
}

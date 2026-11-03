use super::Submission;
use super::sampling_interrupt::SamplingInterrupt;
use super::submission::SubmissionOp;
use crate::McpRefreshReason;
use crate::WithTurnExtensionData;
use crate::agent_communication::AgentCommunicationKind;
use crate::realtime_conversation::handle_audio as handle_realtime_conversation_audio;
use crate::realtime_conversation::handle_close as handle_realtime_conversation_close;
use crate::realtime_conversation::handle_speech as handle_realtime_conversation_speech;
use crate::realtime_conversation::handle_start as handle_realtime_conversation_start;
use crate::realtime_conversation::handle_text as handle_realtime_conversation_text;
use async_channel::Receiver;
use codex_features::Feature;
use codex_otel::set_parent_from_w3c_trace_context;
use tracing::Instrument;
use tracing::debug_span;
use tracing::info_span;

use crate::session::TurnInput;
use crate::session::command_approval::CommandApprovalClaim;
use crate::session::command_approval::QueuedSubmission;
use crate::session::session::Session;
use crate::session::thread_settings;
use crate::session::turn_input;
use crate::state::TaskKind;
use codex_protocol::approvals::ExecApprovalKind;

use crate::config::Config;
use crate::context::ContextualUserFragment;
use crate::context::GuardianApprovedAction;
use crate::review_prompts::resolve_review_request;
use crate::session::spawn_review_thread;
use crate::state::PendingApproval;
use crate::tasks::CompactTask;
use crate::tasks::UserShellCommandPlacement;
use crate::tasks::execute_user_shell_command;
use crate::thread_manager::AgentTreeShutdownFailure;
use crate::thread_manager::thread_store_error_kind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianAssessmentEvent;
use codex_protocol::protocol::GuardianAssessmentStatus;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RealtimeConversationListVoicesResponseEvent;
use codex_protocol::protocol::RealtimeVoicesList;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::ReviewRequest;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::UserShellCommandResponseHandling;
use codex_protocol::protocol::WarningEvent;
use codex_thread_store::PersistContext;

use crate::context_manager::is_instruction_turn_boundary;
use codex_protocol::dynamic_tools::DynamicToolCallResult;
use codex_protocol::mcp::RequestId as ProtocolRequestId;
use codex_protocol::protocol::AgentStatus;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::Peekable;
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use tracing::debug;
use tracing::info;
use tracing::warn;

type SubmissionQueue<'a> = Pin<&'a mut Peekable<Receiver<QueuedSubmission>>>;

/// Only the front write is polled. It stays here if another decline or Stop
/// arrives while we are waiting for it to reach history.
#[derive(Default)]
struct PendingDeclines {
    writes: VecDeque<BoxFuture<'static, ()>>,
}

impl PendingDeclines {
    fn push(
        &mut self,
        mut pending: PendingApproval,
        decision: ReviewDecision,
        span: tracing::Span,
    ) {
        let publish = async move {
            pending.command.resolve(&decision).await;
            pending.reply(decision);
        };
        self.writes.push_back(Box::pin(publish.instrument(span)));
    }

    async fn publish(&mut self) {
        while let Some(write) = self.writes.front_mut() {
            write.await;
            self.writes.pop_front();
        }
    }

    async fn publish_with_interrupt(
        mut self,
        session: &Arc<Session>,
        origin: &Arc<tokio::sync::Mutex<crate::state::TurnState>>,
        active_turn_id: &str,
        mut submissions: SubmissionQueue<'_>,
    ) {
        loop {
            // Desktop declines every open prompt before sending Stop. Only claim
            // consecutive declines for this serving turn. Leave other work queued.
            let next = tokio::select! {
                biased;
                () = self.publish() => return,
                () = session.services.local_agent_runtime.shutdown.cancelled() => break,
                sub = submissions.as_mut().peek() => sub,
            };
            let Some(sub) = next else { break };
            match sub.op.as_protocol() {
                Some(Op::ExecApproval {
                    id,
                    decision: decision @ ReviewDecision::Denied { .. },
                    ..
                }) if sub
                    .approval
                    .as_ref()
                    .is_some_and(|claim| claim.belongs_to_servicer(origin, active_turn_id)) =>
                {
                    let id = id.clone();
                    let decision = decision.clone();
                    let span = submission_dispatch_span(sub);
                    let Some(QueuedSubmission {
                        submission,
                        approval: Some(claim),
                        ..
                    }) = submissions.next().await
                    else {
                        break;
                    };
                    if let Some(accepted) = session
                        .consume_command_approval(&id, &submission.id, claim)
                        .await
                    {
                        drop(accepted.active_guard);
                        self.push(accepted.pending, decision, span);
                    }
                }
                Some(Op::Interrupt) => {
                    if session
                        .abort_command_approval_turn(origin, active_turn_id, self.publish())
                        .instrument(submission_dispatch_span(sub))
                        .await
                    {
                        submissions.next().await;
                    }
                    return;
                }
                _ => break,
            }
        }
        self.publish().await
    }
}

pub async fn interrupt(sess: &Arc<Session>) {
    sess.interrupt_task(sess.active_turn.lock().await).await;
}

pub async fn clean_background_terminals(sess: &Arc<Session>) {
    sess.close_unified_exec_processes().await;
}

pub async fn realtime_conversation_list_voices(sess: &Session, sub_id: String) {
    sess.send_event_raw(Event {
        id: sub_id,
        msg: EventMsg::RealtimeConversationListVoicesResponse(
            RealtimeConversationListVoicesResponseEvent {
                voices: RealtimeVoicesList::builtin(),
            },
        ),
    })
    .await;
}

/// Queues an inter-agent message, then lets the shared pending-work scheduler
/// decide whether an idle session should start a regular turn.
pub async fn inter_agent_communication(
    sess: &Arc<Session>,
    sub_id: String,
    communication: crate::PendingAgentMessage,
    start_options: codex_protocol::turn_input::TurnStartOptions,
) {
    let trigger_turn = communication.trigger_turn;
    let defer_to_next_turn = communication.defer_to_next_turn;
    let completion_wake = trigger_turn
        && communication.id.as_ref().is_some_and(|id| {
            codex_protocol::protocol::is_sub_agent_completion_context_response_item_id(id.as_str())
        });
    let mut start_options = start_options;
    if completion_wake && start_options.turn_trigger.is_none() {
        start_options.turn_trigger = Some("agent_wake".to_string());
    }
    if defer_to_next_turn {
        sess.input_queue
            .queue_turn_inputs_for_next_turn(
                vec![TurnInput::InterAgentCommunication(communication)],
                start_options,
            )
            .await;
        crate::agent_communication::emit_agent_communication_receive(&sub_id);
        sess.maybe_start_turn_for_pending_work_with_sub_id(sub_id)
            .await;
        return;
    }
    sess.input_queue
        .enqueue_mailbox_communication(communication, start_options)
        .await;
    crate::agent_communication::emit_agent_communication_receive(&sub_id);
    if trigger_turn
        || sess.features.enabled(Feature::WakeOnAgentMessages)
        || sess.has_outstanding_durable_sleep()
    {
        sess.maybe_start_turn_for_pending_work_with_sub_id(sub_id)
            .await;
    }
}

pub async fn run_user_shell_command(
    sess: &Arc<Session>,
    sub_id: String,
    command: String,
    timeout_ms: Option<u64>,
    response_handling: UserShellCommandResponseHandling,
    completion: super::AcceptedCompletionDelivery,
) {
    let (turn_context, placement) = match sess.active_turn_context_and_cancellation_token().await {
        Some((turn_context, _cancellation_token)) => {
            (turn_context, UserShellCommandPlacement::ActiveTurn)
        }
        None => (
            sess.new_turn_with_default_settings(sub_id, Default::default())
                .await,
            UserShellCommandPlacement::Detached,
        ),
    };
    let submission_id = sess
        .services
        .unified_exec_manager
        .reserve_user_shell_submission(response_handling.final_delivery)
        .await;
    let session = Arc::clone(sess);
    // Construct the cancellation owner now, not inside the worker's first poll.
    let execution = execute_user_shell_command(
        session,
        Arc::clone(&turn_context),
        command,
        timeout_ms,
        placement,
        response_handling,
        submission_id,
        completion,
    );
    if let Err(error) = sess
        .services
        .unified_exec_manager
        .spawn_user_shell_command(execution)
        .await
    {
        sess.send_event(
            &turn_context,
            EventMsg::Error(error.to_error_event(/*message_prefix*/ None)),
        )
        .await;
    }
}

pub async fn resolve_elicitation(
    sess: &Arc<Session>,
    server_name: String,
    request_id: ProtocolRequestId,
    decision: codex_protocol::approvals::ElicitationAction,
    content: Option<Value>,
    meta: Option<Value>,
) {
    let action = match decision {
        codex_protocol::approvals::ElicitationAction::Accept => ElicitationAction::Accept,
        codex_protocol::approvals::ElicitationAction::Decline => ElicitationAction::Decline,
        codex_protocol::approvals::ElicitationAction::Cancel => ElicitationAction::Cancel,
    };
    let content = match action {
        // Preserve the legacy fallback for clients that only send an action.
        ElicitationAction::Accept => Some(content.unwrap_or_else(|| serde_json::json!({}))),
        ElicitationAction::Decline | ElicitationAction::Cancel => None,
        _ => None,
    };
    let response = ElicitationResponse {
        action,
        content,
        meta,
    };
    let request_id = match request_id {
        ProtocolRequestId::String(value) => {
            rmcp::model::NumberOrString::String(std::sync::Arc::from(value))
        }
        ProtocolRequestId::Integer(value) => rmcp::model::NumberOrString::Number(value),
    };
    if let Err(err) = sess
        .resolve_elicitation(server_name, request_id, response)
        .await
    {
        warn!(
            error = %err,
            "failed to resolve elicitation request in session"
        );
    }
}

/// Propagate a user's exec approval decision to the session.
/// Also optionally applies an execpolicy amendment.
#[allow(
    clippy::await_holding_invalid_type,
    reason = "the accepted claim excludes turn replacement until policy persistence finishes"
)]
async fn resolve_exec_approval(
    sess: &Arc<Session>,
    approval_id: String,
    _turn_id: Option<String>,
    decision: ReviewDecision,
    submission_id: &str,
    claim: Option<CommandApprovalClaim>,
    submissions: Option<SubmissionQueue<'_>>,
) {
    let Some(claim) = claim else {
        return;
    };
    let Some(accepted) = sess
        .consume_command_approval(&approval_id, submission_id, claim)
        .await
    else {
        return;
    };
    // A valid callback does not broaden a managed one-time command grant.
    let mut pending = accepted.pending;
    let decision = pending.validate(decision);
    let amendment_error = if let ReviewDecision::ApprovedExecpolicyAmendment {
        proposed_execpolicy_amendment,
    } = &decision
    {
        sess.persist_execpolicy_amendment(&accepted.codex_home, proposed_execpolicy_amendment)
            .await
            .err()
    } else {
        None
    };
    // The accepted claim retains active-turn exclusion through policy persistence.
    // Release it before event delivery or the exact-origin abort cleanup acquires it again.
    drop(accepted.active_guard);
    if let Some(err) = amendment_error {
        let message = format!("Failed to apply execpolicy amendment: {err}");
        tracing::warn!("{message}");
        let warning = EventMsg::Warning(WarningEvent { message });
        sess.send_event_raw(Event {
            id: accepted.turn_id.clone(),
            msg: warning,
        })
        .await;
    }
    if matches!(decision, ReviewDecision::Denied { .. })
        && let Some(submissions) = submissions
    {
        let mut declines = PendingDeclines::default();
        declines.push(pending, decision, tracing::Span::current());
        declines
            .publish_with_interrupt(
                sess,
                &accepted.turn,
                &accepted.servicing_turn_id,
                submissions,
            )
            .await;
        return;
    }
    if decision == ReviewDecision::Abort
        && (pending.kind != ExecApprovalKind::HumanCommand
            || accepted.turn_id == accepted.servicing_turn_id)
    {
        sess.abort_command_approval_turn(
            &accepted.turn,
            &accepted.servicing_turn_id,
            pending.command.resolve(&decision),
        )
        .await;
    } else {
        pending.command.resolve(&decision).await;
    }
    pending.reply(decision);
}

#[cfg(test)]
pub(super) async fn exec_approval(
    sess: &Arc<Session>,
    approval_id: String,
    turn_id: Option<String>,
    decision: ReviewDecision,
    submission_id: &str,
    claim: Option<CommandApprovalClaim>,
) {
    resolve_exec_approval(
        sess,
        approval_id,
        turn_id,
        decision,
        submission_id,
        claim,
        None,
    )
    .await;
}

async fn cancel_patch_approval(sess: &Arc<Session>, id: &str, expected_turn_id: Option<&str>) {
    let Some((pending, _)) = sess.take_pending_approval(id, expected_turn_id).await else {
        return;
    };
    sess.abort_turn_if_active(
        &pending.turn_id,
        TurnAbortReason::Interrupted,
        /*error*/ None,
    )
    .await;
    pending.reply(ReviewDecision::Abort);
}

pub async fn dynamic_tool_response(
    sess: &Arc<Session>,
    id: String,
    response: DynamicToolCallResult,
) {
    sess.notify_dynamic_tool_response(&id, response).await;
}

pub fn refresh_mcp_servers(sess: &Session) {
    sess.services.mcp_runtime.reconnect_on_next_refresh();
    sess.request_mcp_runtime_refresh(McpRefreshReason::ExplicitServerReconnect);
}

pub async fn reload_user_config(sess: &Arc<Session>) {
    Box::pin(sess.reload_user_config_layer()).await;
}

pub async fn compact(sess: &Arc<Session>, sub_id: String) {
    let local_reset = sess.enabled(Feature::TokenBudget);
    // Validate before scheduling inline compaction or replacing a turn. Ordinary turn construction
    // validates again after teardown, when a Guardian refresh may have landed.
    let admission = if local_reset {
        Ok(())
    } else {
        let state = sess.state.lock().await;
        let configuration = &state.session_configuration;
        configuration.validate(&configuration.environments)
    };
    if let Err(error) = admission {
        let message = format!("Cannot start /compact. {error}");
        // Keep the active turn's status and order the notice with turn registration.
        let active = sess.active_turn.lock().await;
        let status = sess.agent_status.borrow();
        let turn_in_progress = active
            .as_ref()
            .is_some_and(|turn| turn.task.is_some() || matches!(*status, AgentStatus::Running));
        let msg = if turn_in_progress {
            EventMsg::Warning(WarningEvent { message })
        } else {
            drop(status);
            sess.agent_status
                .send_replace(AgentStatus::Errored(message.clone()));
            EventMsg::Error(ErrorEvent {
                misalignment: None,
                message,
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            })
        };
        if let Err(error) = sess.tx_event.try_send(Event { id: sub_id, msg }) {
            debug!(%error, "dropping compaction rejection because the event channel is closed");
        }
        return;
    }
    let unsupported_turn = loop {
        let changed = sess.active_turn_transition.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        {
            let active = sess.active_turn.lock().await;
            if active.as_ref().is_none_or(|turn| turn.finishing.is_none()) {
                break match active
                    .as_ref()
                    .and_then(|active| active.task.as_ref())
                    .filter(|task| !task.cancellation_token.is_cancelled())
                {
                    Some(task) => match task.kind {
                        TaskKind::Regular => {
                            super::inline_compaction::request(&task.turn_context);
                            return;
                        }
                        TaskKind::Compact => return,
                        TaskKind::Review => Some(Arc::clone(&task.turn_context)),
                    },
                    None => None,
                };
            }
        }
        // A finishing task cannot accept inline compaction or be replaced.
        changed.await;
    };
    if let Some(turn_context) = unsupported_turn {
        sess.send_event(
            &turn_context,
            EventMsg::Warning(WarningEvent {
                message: "Wait for the review to finish before compacting.".to_string(),
            }),
        )
        .await;
        return;
    }
    // Stop the old turn before the compact task picks up the next turn's environments.
    sess.abort_all_tasks(TurnAbortReason::Replaced).await;
    let turn_context = if local_reset {
        sess.new_turn_with_default_settings(sub_id, Default::default())
            .await
    } else {
        let Ok((turn_context, _)) = sess
            .new_turn_with_sub_id(sub_id, Default::default(), Default::default())
            .await
        else {
            return;
        };
        turn_context
    };

    sess.spawn_task(turn_context, Vec::new(), CompactTask).await;
}

pub(super) async fn persist_thread_memory_mode_update(
    sess: &Arc<Session>,
    mode: ThreadMemoryMode,
) -> anyhow::Result<()> {
    let live_thread = sess.live_thread_for_persistence("update thread memory mode")?;
    live_thread.persist(PersistContext::Standard).await?;
    live_thread.flush().await?;
    live_thread
        .update_memory_mode(mode, /*include_archived*/ false)
        .await?;
    live_thread.flush().await?;
    Ok(())
}

/// Persists thread-level memory mode metadata for the active session.
///
/// This does not involve the model and only affects whether the thread is
/// eligible for future memory generation.
pub async fn set_thread_memory_mode(sess: &Arc<Session>, sub_id: String, mode: ThreadMemoryMode) {
    if let Err(err) = persist_thread_memory_mode_update(sess, mode).await {
        warn!("Failed to persist thread memory mode update to rollout: {err}");
        let event = Event {
            id: sub_id,
            msg: EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: err.to_string(),
                codex_error_info: Some(CodexErrorInfo::Other),
            }),
        };
        sess.send_event_raw(event).await;
    }
}

pub(super) async fn shutdown_session_runtime(sess: &Arc<Session>) {
    let may_wake_root = stop_session_execution(sess).await;
    // The legacy path still drains already accepted shell and completion producers.
    // It does not promise the durable path's authoritative process-exit acknowledgement.
    sess.services
        .unified_exec_manager
        .drain_user_shell_commands()
        .await;
    sess.services
        .unified_exec_manager
        .startup_publications
        .close();
    sess.services
        .unified_exec_manager
        .terminate_all_processes(/*graceful*/ false)
        .await;
    if let Err(err) = sess.services.code_mode_service.shutdown().await {
        sess.services.local_agent_runtime.record_shutdown_failure(
            AgentTreeShutdownFailure::operation_failed(
                "session_shutdown",
                "code_mode",
                Some(sess.thread_id),
                "code_mode_error",
            ),
        );
        warn!("failed to shutdown code mode session: {err}");
    }
    shutdown_session_services(sess).await;
    if let Err(error) = persist_completion_mailbox_before_shutdown(sess, may_wake_root).await {
        let runtime = &sess.services.local_agent_runtime;
        if runtime.suspension_root().is_some() {
            runtime.record_shutdown_failure(AgentTreeShutdownFailure::operation_failed(
                "tree_suspension",
                "persist_child_result",
                Some(sess.thread_id),
                "completion_history_unavailable",
            ));
        }
        sess.quarantine_history(format!("completion shutdown drain failed: {error}"));
        sess.close_history_publication().await;
    }
    crate::hook_runtime::run_session_end_hooks(sess).await;
    emit_thread_stop_lifecycle(sess).await;
}

pub(super) async fn stop_session_execution(sess: &Arc<Session>) -> bool {
    sess.approval_publications.close();
    if let Some(reporting) = &sess.outcome_reporting {
        reporting.handoffs.close();
    }
    let runtime = &sess.services.local_agent_runtime;
    // Aborting a task can change its status. Capture the user's wake policy first.
    let may_wake_root = runtime.suspension_root() == Some(sess.thread_id)
        && (sess.has_outstanding_durable_sleep() || sess.should_wake_on_agent_messages().await);
    let startup_prewarm = {
        let mut state = sess.state.lock().await;
        // Stop admission and take the current warmup together so resume cannot replace it.
        state.shutting_down = true;
        state.take_session_startup_prewarm()
    };
    sess.services
        .unified_exec_manager
        .shutdown_user_shell_commands()
        .await;
    if let Some(startup_prewarm) = startup_prewarm {
        startup_prewarm.abort().await;
    }
    let (conversation_shutdown, ()) = tokio::join!(
        sess.conversation.shutdown(),
        sess.abort_all_tasks(TurnAbortReason::Interrupted),
    );
    if let Err(err) = conversation_shutdown {
        warn!("failed to shut down realtime conversation: {err}");
    }
    if let Some(reporting) = &sess.outcome_reporting {
        reporting.handoffs.wait().await;
    }
    // Abort cannot take a task that detached to publish its terminal event.
    // Its input-recording token can already be cancelled while the turn is still finishing.
    loop {
        let changed = sess.active_turn_transition.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if !sess
            .active_turn
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| turn.finishing.is_some())
        {
            break;
        }
        changed.await;
    }
    // The slot can clear before the terminal write flushes.
    sess.await_history_publication().await;
    // No next turn will consume injections deferred behind a follow-up. Save
    // them before draining native mail or closing the rollout writer.
    let injected = sess.input_queue.take_injected_mail().await;
    if !injected.is_empty() {
        let context = sess.new_inject_items_context().await;
        sess.record_annotated_conversation_items(&context, context.model_info(), injected)
            .await;
    }
    super::async_compaction::shutdown(sess).await;
    let shell_snapshot_prewarm = sess.state.lock().await.shell_snapshot_prewarm.take();
    if let Some(shell_snapshot_prewarm) = shell_snapshot_prewarm {
        shell_snapshot_prewarm.abort();
        let _ = shell_snapshot_prewarm.await;
    }
    may_wake_root
}

pub(super) async fn persist_completion_mailbox_before_shutdown(
    sess: &Arc<Session>,
    may_wake_root: bool,
) -> CodexResult<()> {
    sess.drain_observed_communications().await;
    sess.submission_admission.drain_accepted_completions().await;
    // Code Mode's accepted source-aware receipts use the canonical publisher too.
    // Their producers are stopped by the preceding runtime teardown, not by closing history.
    sess.drain_code_mode_messages().await;
    // Cancelled prompts and process startup handoffs can still publish terminal records.
    sess.approval_publications.wait().await;
    let writes = &sess.services.unified_exec_manager.startup_publications;
    writes.close();
    writes.wait().await;
    let runtime = &sess.services.local_agent_runtime;
    let suspending = runtime.suspension_root().is_some();
    if suspending && sess.submission_admission.requires_reload() {
        return Err(CodexErr::Fatal(
            "cannot hand off completion history before canonical reload".to_string(),
        ));
    }
    if !sess.submission_admission.requires_reload() {
        sess.check_history_publication()?;
        let mut pending = Vec::new();
        let mut previous_turn = None;
        let draining_root_mail = sess
            .input_queue
            .has_mailbox_items_matching(|mail| {
                mail.recipient.is_root()
                    && mail.kind() == Some(AgentCommunicationKind::ParentMessage)
                    && mail.awaits_result_write()
            })
            .await;
        if (suspending || draining_root_mail) && sess.live_thread().is_some() {
            pending = sess.input_queue.drain_shutdown_results().await;
            if may_wake_root || !pending.is_empty() {
                let state = sess.state.lock().await;
                previous_turn = state.last_started_turn_id.clone().or_else(|| {
                    state
                        .turn_attribution
                        .as_ref()
                        .map(|turn| turn.turn_id.clone())
                });
            }
        }
        let has_native_results = !pending.is_empty();
        if has_native_results {
            let context = sess
                .new_turn_with_default_settings(
                    previous_turn
                        .clone()
                        .unwrap_or_else(super::new_submission_id),
                    Default::default(),
                )
                .await;
            for result in pending {
                sess.record_inter_agent_communication(&context, context.model_info(), result)
                    .await;
            }
        }
        let has_canonical_results = sess.drain_completion_mailbox().await?;
        if may_wake_root
            && sess.live_thread().is_some()
            && (has_native_results || has_canonical_results)
        {
            if let Some(turn_id) = previous_turn {
                runtime.record_root_wake_after(turn_id);
            } else {
                runtime.record_shutdown_failure(AgentTreeShutdownFailure::operation_failed(
                    "tree_suspension",
                    "record_root_wake",
                    Some(sess.thread_id),
                    "missing_previous_turn",
                ));
            }
        }
    }
    sess.close_history_publication().await;
    Ok(())
}

pub(super) async fn shutdown_session_services(sess: &Arc<Session>) {
    sess.hooks().shutdown().await;
    sess.async_hook_results.close();
    while sess.async_hook_results.try_recv().is_ok() {}
    sess.stop_mcp_prewarm_worker().await;
    {
        let _refresh = sess.mcp_refresh.acquire("shutdown").await;
        sess.mcp_refresh.close();
    }
    sess.wait_for_apps_tool_refresh().await;
    sess.services.mcp_runtime.shutdown().await;
}

pub(super) async fn emit_thread_stop_lifecycle(sess: &Session) {
    for contributor in sess.services.extensions.thread_lifecycle_contributors() {
        contributor
            .on_thread_stop(codex_extension_api::ThreadStopInput {
                session_store: &sess.services.session_extension_data,
                thread_store: &sess.services.thread_extension_data,
            })
            .await;
    }
}

pub async fn shutdown(sess: &Arc<Session>, sub_id: String) -> bool {
    shutdown_session_runtime(sess).await;
    info!("Shutting down Codex instance");
    let history = sess.clone_history().await;
    let turn_count = history
        .annotated_items()
        .iter()
        .filter(|item| is_instruction_turn_boundary(item))
        .count();
    sess.services.session_telemetry.counter(
        "codex.conversation.turn.count",
        i64::try_from(turn_count).unwrap_or(0),
        &[],
    );

    // Gracefully flush and shutdown thread persistence on session end so tests
    // that inspect durable state do not race with the background writer.
    if let Some(live_thread) = sess.live_thread() {
        match live_thread.shutdown().await {
            Ok(()) => sess.submission_admission.acknowledge_writer_closed(),
            Err(e) => {
                sess.services.local_agent_runtime.record_shutdown_failure(
                    AgentTreeShutdownFailure::operation_failed(
                        "session_shutdown",
                        "close_persistence",
                        Some(sess.thread_id),
                        thread_store_error_kind(&e),
                    ),
                );
                warn!("failed to shutdown thread persistence: {e}");
                let event = Event {
                    id: sub_id.clone(),
                    msg: EventMsg::Error(ErrorEvent {
                        misalignment: None,
                        message: "Failed to shutdown thread persistence".to_string(),
                        codex_error_info: Some(CodexErrorInfo::Other),
                    }),
                };
                sess.services
                    .rollout_thread_trace
                    .record_protocol_event(&event.msg);
                sess.deliver_event_raw(event).await;
            }
        }
    }

    let event = Event {
        id: sub_id,
        msg: EventMsg::ShutdownComplete,
    };
    sess.services
        .rollout_thread_trace
        .record_protocol_event(&event.msg);
    sess.services
        .rollout_thread_trace
        .record_ended(codex_rollout_trace::RolloutStatus::Completed);
    sess.deliver_event_raw(event).await;
    true
}

pub async fn review(
    sess: &Arc<Session>,
    config: &Arc<Config>,
    sub_id: String,
    review_request: ReviewRequest,
) {
    let turn_context = sess
        .new_turn_with_default_settings(sub_id.clone(), Default::default())
        .await;
    sess.maybe_emit_model_warnings_for_turn(turn_context.as_ref())
        .await;
    #[allow(deprecated)]
    match resolve_review_request(review_request, &turn_context.cwd) {
        Ok(resolved) => {
            spawn_review_thread(
                Arc::clone(sess),
                Arc::clone(config),
                turn_context.clone(),
                sub_id,
                resolved,
            )
            .await;
        }
        Err(err) => {
            let event = Event {
                id: sub_id,
                msg: EventMsg::Error(ErrorEvent {
                    misalignment: None,
                    message: err.to_string(),
                    codex_error_info: Some(CodexErrorInfo::Other),
                }),
            };
            sess.send_event(&turn_context, event.msg).await;
        }
    }
}

pub(super) async fn submission_loop(
    sess: Arc<Session>,
    config: Arc<Config>,
    rx_sub: Receiver<QueuedSubmission>,
) {
    let submissions = rx_sub.clone().peekable();
    tokio::pin!(submissions);
    // Session shutdown and tree shutdown both use the existing teardown handler.
    let mut shutdown_received = false;
    let mut admission_updates = sess.services.extensions.turn_start_admission_updates();
    let mut catalog_updates = sess.services.models_manager.model_catalog_updates();
    if let Some(updates) = &mut catalog_updates {
        // A resumed chat must also consume a catalog fetched before it was opened.
        updates.mark_changed();
    }
    let mut durable_shutdown = super::durable_shutdown::DurableShutdown::default();
    let mut mailbox = sess.input_queue.mailbox_updates();
    if let Some(updates) = &mut mailbox {
        updates.mark_changed();
    }
    loop {
        let QueuedSubmission {
            submission: mut sub,
            approval,
            user_shell_completion,
        } = tokio::select! {
            biased;
            _ = sess.services.local_agent_runtime.shutdown.cancelled(), if !durable_shutdown.has_started() => {
                if sess.services.local_agent_runtime.suspension_root().is_some() {
                    // Keep accepting results until all direct children stop, then drain
                    // buffered submissions before deciding which parent work to hand off.
                    let runtime = &sess.services.local_agent_runtime;
                    tokio::join!(
                        async {
                            runtime.wait_for_children(sess.thread_id).await;
                            rx_sub.close();
                        },
                        async {
                            while let Some(sub) = submissions.next().await {
                                let sub = sub.submission;
                                if let SubmissionOp::Protocol(op) = sub.op
                                    && let Op::InterAgentCommunication { communication, start_options } = *op
                                    && sub.message_delivery.as_ref().is_some_and(crate::agent_communication::MessageDelivery::awaits_result_write)
                                {
                                    let mail = crate::PendingAgentMessage::new(communication, sub.message_delivery);
                                    inter_agent_communication(&sess, sub.id, mail, start_options).await;
                                }
                            }
                        },
                    );
                }
                shutdown_received = super::turn_suspension::stop_tree_member(&sess).await;
                break;
            }
            update = async {
                match &mut catalog_updates {
                    Some(updates) => updates.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if update.is_err() {
                    catalog_updates = None;
                } else {
                    super::model_catalog_settings::apply(&sess).await;
                }
                continue;
            }
            sub = submissions.next() => match sub {
                Some(sub) => sub,
                None => break,
            },
            _ = sess.input_queue.pending_work_wake.notified() => {
                sess.maybe_start_turn_for_pending_work().await;
                continue;
            }
            update = async {
                match &mut admission_updates {
                    Some(updates) => updates.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if update.is_err() {
                    admission_updates = None;
                } else {
                    // Recheck the normal gate: another pause or shutdown may have
                    // begun since this notification, and mail must remain queued.
                    sess.maybe_start_turn_for_pending_work().await;
                }
                continue;
            }
            update = async {
                match &mut mailbox {
                    Some(updates) => updates.changed().await.map(|()| *updates.borrow_and_update()),
                    None => std::future::pending().await,
                }
            } => {
                match update {
                    Ok(true) if !sess.submission_admission.requires_reload() => {
                        sess.input_queue.notify_mailbox();
                        if sess.features.enabled(Feature::WakeOnAgentMessages)
                            || sess.has_outstanding_durable_sleep()
                        {
                            sess.maybe_start_turn_for_pending_work().await;
                        }
                    }
                    Ok(true) | Ok(false) => {}
                    Err(_) => mailbox = None,
                }
                continue;
            }
        };
        if sess.submission_admission.requires_reload()
            && !matches!(
                sub.op.as_protocol(),
                Some(
                    Op::Shutdown
                        | Op::ShutdownDurably { .. }
                        | Op::ThreadRollback { .. }
                        | Op::ThreadRollbackMaterialized { .. }
                )
            )
        {
            rx_sub.close();
            // Drain already accepted work so a queued rollback still receives
            // its correlated indeterminate result. Reply-bearing ops are dropped.
            continue;
        }
        let rollback_submission = matches!(
            sub.op.as_protocol(),
            Some(Op::ThreadRollback { .. } | Op::ThreadRollbackMaterialized { .. })
        );
        if matches!(sub.op.as_protocol(), Some(Op::ResolveElicitation { .. })) {
            debug!(
                thread_id = %sess.thread_id(),
                submission_id = %sub.id,
                operation = sub.op.kind(),
                "Submission"
            );
        } else {
            debug!(
                thread_id = %sess.thread_id(),
                submission_id = %sub.id,
                operation = sub.op.kind(),
                parent_turn_id = ?sub.parent_turn_id,
                root_turn_id = ?sub.root_turn_id,
                op = ?sub.op,
                "Submission"
            );
        }
        let dispatch_span = submission_dispatch_span(&sub);
        let residency_guard = sub.residency_guard.take();
        let should_exit = async {
            let op = match sub.op {
                SubmissionOp::Answer(reply) => {
                    reply.dispatch(&sess).await;
                    return false;
                }
                SubmissionOp::TurnInput {
                    request,
                    mode,
                    reply,
                } => {
                    let request = WithTurnExtensionData {
                        request: *request,
                        turn_extension_init: sub.turn_extension_init,
                    };
                    // Keep the link on the dispatch even when trace-level input spans are enabled.
                    let result = turn_input::admit(
                        &sess,
                        &dispatch_span,
                        request,
                        mode,
                        sub.id.clone(),
                        /*realtime_admission*/ None,
                    )
                    .await;
                    let _ = reply.send(result);
                    return false;
                }
                SubmissionOp::AttachEnvironment(request) => {
                    request.apply(&sess, sub.id).await;
                    return false;
                }
                SubmissionOp::StopWorker(reply) => {
                    SamplingInterrupt::request(&sess, Some(reply)).await;
                    return false;
                }
                SubmissionOp::Protocol(op) => *op,
            };
            match op {
                Op::Interrupt => {
                    interrupt(&sess).await;
                    false
                }
                Op::InterruptAgent => {
                    SamplingInterrupt::request(&sess, /*slot_reply*/ None).await;
                    false
                }
                Op::InterruptIfNoPendingInput { turn_id, reply } => {
                    sess.interrupt_turn_if_no_pending_input(&turn_id, reply)
                        .await;
                    false
                }
                Op::CleanBackgroundTerminals => {
                    clean_background_terminals(&sess).await;
                    false
                }
                Op::RealtimeConversationStart(params) => {
                    if let Err(err) =
                        handle_realtime_conversation_start(&sess, sub.id.clone(), params).await
                    {
                        sess.send_event_raw(Event {
                            id: sub.id.clone(),
                            msg: EventMsg::Error(ErrorEvent {
                                misalignment: None,
                                message: err.to_string(),
                                codex_error_info: Some(CodexErrorInfo::Other),
                            }),
                        })
                        .await;
                    }
                    false
                }
                Op::RealtimeConversationAttach {
                    params,
                    options,
                    reply,
                } => {
                    let result =
                        crate::realtime_conversation::handle_attach(&sess, sub.id, params, options)
                            .await;
                    let _ = reply.send(result);
                    false
                }
                Op::RealtimeConversationAttachStream {
                    params,
                    transport,
                    reply,
                } => {
                    let result = crate::realtime_conversation::handle_attach_stream(
                        &sess, sub.id, params, transport,
                    )
                    .await;
                    let _ = reply.send(result);
                    false
                }
                Op::RealtimeConversationEnd {
                    realtime_session_id,
                    reply,
                } => {
                    crate::realtime_conversation::handle_end(
                        &sess,
                        sub.id,
                        &realtime_session_id,
                        reply,
                    )
                    .await;
                    false
                }
                Op::RealtimeConversationDetach {
                    realtime_session_id,
                    reply,
                } => {
                    crate::realtime_conversation::handle_detach(&sess, &realtime_session_id, reply)
                        .await;
                    false
                }
                Op::RealtimeConversationAudio(params) => {
                    handle_realtime_conversation_audio(&sess, sub.id.clone(), params).await;
                    false
                }
                Op::RealtimeConversationText(params) => {
                    handle_realtime_conversation_text(&sess, sub.id.clone(), params).await;
                    false
                }
                Op::RealtimeConversationSpeech(params) => {
                    handle_realtime_conversation_speech(&sess, sub.id.clone(), params).await;
                    false
                }
                Op::RealtimeConversationClose => {
                    handle_realtime_conversation_close(&sess, sub.id.clone()).await;
                    false
                }
                Op::RealtimeConversationListVoices => {
                    realtime_conversation_list_voices(&sess, sub.id.clone()).await;
                    false
                }
                Op::RecoverTurn {
                    thread_settings,
                    start_options,
                    expected_previous_turn_id,
                    reply,
                } => {
                    let result = turn_input::handle_recovery(
                        &sess,
                        WithTurnExtensionData {
                            request: thread_settings,
                            turn_extension_init: sub.turn_extension_init,
                        },
                        start_options,
                        sub.id.clone(),
                        expected_previous_turn_id,
                    )
                    .await;
                    let _ = reply.send(result);
                    false
                }
                Op::ContinueTurn { reply } => {
                    let result = turn_input::handle_user_continuation(&sess).await;
                    let _ = reply.send(result);
                    false
                }
                Op::SuspendTurnAndShutdown { reply } => {
                    let result =
                        super::turn_suspension::suspend_turn_and_shutdown(&sess, sub.id.clone())
                            .await;
                    // Exit only after history is durable and its writer has closed; an error
                    // must leave responsibility for the thread with the current worker.
                    let should_exit = matches!(
                        &result,
                        Ok(codex_protocol::turn_input::SuspendTurnOutcome::Suspended { .. })
                    );
                    let _ = reply.send(result);
                    should_exit
                }
                Op::ThreadSettings {
                    thread_settings,
                    reply,
                } => {
                    let thread_settings = WithTurnExtensionData {
                        request: thread_settings,
                        turn_extension_init: sub.turn_extension_init,
                    };
                    thread_settings::update(&sess, sub.id.clone(), thread_settings, reply).await;
                    false
                }
                Op::ReplaceDynamicTools { tools, reply } => {
                    let _ = reply.send(sess.replace_dynamic_tools(tools).await);
                    false
                }
                Op::TurnSettings {
                    turn_id,
                    update,
                    reply,
                } => {
                    let outcome = sess.apply_turn_settings(&turn_id, update).await;
                    let _ = reply.send(outcome);
                    false
                }
                Op::InterAgentCommunication {
                    communication,
                    start_options,
                } => {
                    let communication =
                        crate::PendingAgentMessage::new(communication, sub.message_delivery);
                    inter_agent_communication(&sess, sub.id.clone(), communication, start_options)
                        .await;
                    false
                }
                Op::ExecApproval {
                    id: approval_id,
                    turn_id,
                    decision,
                } => {
                    resolve_exec_approval(
                        &sess,
                        approval_id,
                        turn_id,
                        decision,
                        &sub.id,
                        approval,
                        Some(submissions.as_mut()),
                    )
                    .await;
                    false
                }
                Op::CancelPatchApproval { id, turn_id } => {
                    cancel_patch_approval(&sess, &id, Some(&turn_id)).await;
                    false
                }
                Op::PatchApproval {
                    id,
                    decision: ReviewDecision::Abort,
                } => {
                    cancel_patch_approval(&sess, &id, /*expected_turn_id*/ None).await;
                    false
                }
                Op::PatchApproval { id, decision } => {
                    sess.notify_approval(&id, decision).await;
                    false
                }
                Op::DynamicToolResponse { id, response } => {
                    dynamic_tool_response(&sess, id, DynamicToolCallResult::ContentItems(response))
                        .await;
                    false
                }
                Op::DynamicToolResult { id, response } => {
                    dynamic_tool_response(&sess, id, response).await;
                    false
                }
                Op::RefreshMcpServers => {
                    refresh_mcp_servers(&sess);
                    false
                }
                Op::ActivateMcpServer {
                    server_name,
                    environment_id,
                } => {
                    let server = if let Some(environment_id) = environment_id {
                        codex_mcp::McpServerKey::in_environment(environment_id, server_name)
                    } else {
                        codex_mcp::McpServerKey::unscoped(server_name)
                    };
                    sess.activate_mcp_server(server).await;
                    false
                }
                Op::ReloadUserConfig => {
                    reload_user_config(&sess).await;
                    false
                }
                Op::Compact => {
                    compact(&sess, sub.id.clone()).await;
                    false
                }
                Op::ThreadRollback { num_turns } => {
                    super::rollback::thread_rollback(&sess, sub.id.clone(), num_turns).await
                }
                Op::ThreadRollbackMaterialized {
                    num_turns,
                    expected_start_turn_id,
                    expected_start_item_id,
                    expected_turn_count,
                } => {
                    super::rollback::thread_rollback_materialized(
                        &sess,
                        sub.id.clone(),
                        num_turns,
                        expected_start_turn_id,
                        expected_start_item_id,
                        expected_turn_count,
                    )
                    .await
                }
                Op::SetThreadMemoryMode { mode } => {
                    set_thread_memory_mode(&sess, sub.id.clone(), mode).await;
                    false
                }
                Op::RunUserShellCommand {
                    command,
                    timeout_ms,
                    response_handling,
                } => {
                    let Some(completion) = user_shell_completion else {
                        sess.send_event_raw(Event {
                            id: sub.id.clone(),
                            msg: EventMsg::Error(
                                CodexErr::InvalidRequest(
                                    "user-shell command has no accepted completion authority"
                                        .into(),
                                )
                                .to_error_event(/*message_prefix*/ None),
                            ),
                        })
                        .await;
                        return false;
                    };
                    run_user_shell_command(
                        &sess,
                        sub.id.clone(),
                        command,
                        timeout_ms,
                        response_handling,
                        completion,
                    )
                    .await;
                    false
                }
                Op::ResolveElicitation {
                    server_name,
                    request_id,
                    decision,
                    content,
                    meta,
                } => {
                    resolve_elicitation(&sess, server_name, request_id, decision, content, meta)
                        .await;
                    false
                }
                Op::Shutdown => {
                    if durable_shutdown.has_started() {
                        match durable_shutdown.run(&sess, sub.id.clone()).await {
                            Ok(()) => true,
                            Err(error) => {
                                warn!(%error, "durable shutdown remains pending");
                                false
                            }
                        }
                    } else {
                        shutdown(&sess, sub.id.clone()).await
                    }
                }
                Op::ShutdownDurably { reply } => {
                    let result = durable_shutdown.run(&sess, sub.id.clone()).await;
                    let complete = result.is_ok();
                    let _ = reply.send(result);
                    complete
                }
                Op::PrepareOwnershipHandoff {
                    submitted,
                    reply,
                    release,
                } => {
                    let result = match submitted.await {
                        Ok(()) => super::ownership_handoff::prepare(&sess, &rx_sub, release).await,
                        Err(_) => Err(CodexErr::TurnAborted),
                    };
                    let _ = reply.send(result);
                    false
                }
                Op::Review { review_request } => {
                    review(&sess, &config, sub.id.clone(), review_request).await;
                    false
                }
                Op::ApproveGuardianDeniedAction { event } => {
                    approve_guardian_denied_action(&sess, event).await;
                    false
                }
                _ => false, // Ignore unknown ops; enum is non_exhaustive to allow extensions.
            }
        }
        .instrument(dispatch_span.clone())
        .await;
        drop(residency_guard);
        if should_exit {
            // Submission admission switches to reload-required before an indeterminate rollback
            // error is delivered. Closing the receiver here finalizes that quarantine and ensures
            // no work runs against live context that may disagree with durable history.
            rx_sub.close();
            shutdown_received = !rollback_submission;
            break;
        }
    }
    // If the submission loop exits because the channel closed without an
    // explicit shutdown op, still run session teardown.
    if !shutdown_received {
        shutdown_session_runtime(&sess).await;
        if let Some(live_thread) = sess.live_thread() {
            match live_thread.shutdown().await {
                Ok(()) => sess.submission_admission.acknowledge_writer_closed(),
                Err(err) => {
                    sess.services.local_agent_runtime.record_shutdown_failure(
                        AgentTreeShutdownFailure::operation_failed(
                            "session_shutdown",
                            "close_persistence_after_channel_closed",
                            Some(sess.thread_id),
                            thread_store_error_kind(&err),
                        ),
                    );
                    warn!(
                        "failed to shutdown thread persistence after submission channel closed: {err}"
                    );
                }
            }
        }
        sess.services
            .rollout_thread_trace
            .record_ended(codex_rollout_trace::RolloutStatus::Aborted);
    }
    debug!("Agent loop exited");
}

async fn approve_guardian_denied_action(sess: &Arc<Session>, event: GuardianAssessmentEvent) {
    if event.status != GuardianAssessmentStatus::Denied {
        warn!(
            review_id = event.id.as_str(),
            "ignoring approval for non-denied Guardian assessment"
        );
        return;
    }

    let approved_action = serde_json::json!({
        "action": &event.action,
        "outcome": "allowed",
    });
    let approved_action_json = match serde_json::to_string_pretty(&approved_action) {
        Ok(approved_action_json) => approved_action_json,
        Err(error) => {
            warn!(%error, review_id = event.id.as_str(), "failed to serialize approved Guardian action");
            return;
        }
    };
    let items = vec![ContextualUserFragment::into(GuardianApprovedAction::new(
        approved_action_json,
    ))];

    sess.inject_no_new_turn(items, /*current_turn_context*/ None)
        .await;
}

pub(super) fn submission_dispatch_span(sub: &Submission) -> tracing::Span {
    let op_name = sub.op.kind();
    let span_name = format!("op.dispatch.{op_name}");
    let dispatch_span = match sub.op.as_protocol() {
        Some(Op::RealtimeConversationAudio(_)) => {
            debug_span!(
                "submission_dispatch",
                otel.name = span_name.as_str(),
                submission.id = sub.id.as_str(),
                codex.op = op_name
            )
        }
        _ => info_span!(
            "submission_dispatch",
            otel.name = span_name.as_str(),
            submission.id = sub.id.as_str(),
            codex.op = op_name
        ),
    };
    if let Some(trace) = sub.trace.as_ref()
        && !set_parent_from_w3c_trace_context(&dispatch_span, trace)
    {
        warn!(
            submission.id = sub.id.as_str(),
            "ignoring invalid submission trace carrier"
        );
    }
    dispatch_span
}

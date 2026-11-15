//! Shared single-recipient preparation and admission; lifecycle aggregation belongs to callers.

use super::*;
use crate::agent::agent_resolver::resolve_controlled_v1_agent_target;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::control::AgentInputTarget;
use crate::agent::control::AgentModelInputOrigin;
use crate::agent::control::QueuedInputObservationParams;
use crate::agent::control::ResponseObservationSubmission;
use crate::agent::input_policy::SendInputMode;
use crate::agent::response_observation::FinalResponseObservation;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_input::SendInputAdmissionStatus;
use crate::tools::handlers::multi_agents_input::SendInputResult;
use codex_protocol::WakeEventMailboxSubscription;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use codex_thread_store::MailboxFinalSubscriptionRequest;
use std::sync::Arc;

pub(super) async fn resolve_receiver(
    session: &Arc<Session>,
    target: &str,
    mode: SendInputMode,
) -> Result<ThreadId, FunctionCallError> {
    if matches!(mode, SendInputMode::Mailbox(_))
        && let Ok(receiver) = ThreadId::from_string(target.strip_prefix("id:").unwrap_or(target))
    {
        // Mailbox identity resolution must not load or adopt a runtime.
        return Ok(receiver);
    }
    resolve_controlled_v1_agent_target(session, target).await
}

pub(super) struct PreparedReceiver {
    pub(super) agent: CollabAgentRef,
    thread: Option<Arc<crate::CodexThread>>,
    pub(super) mode: SendInputMode,
    // Keep a restored V2 receiver resident through its input admission.
    _residency_pin: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

pub(super) async fn prepare_receiver(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    receiver: ThreadId,
    mode: SendInputMode,
    interrupt: bool,
) -> Result<PreparedReceiver, FunctionCallError> {
    if receiver == session.thread_id {
        return Err(FunctionCallError::RespondToModel(
            "an agent cannot send input to itself; continue the current turn directly".to_string(),
        ));
    }
    let control = session
        .services
        .local_agent_runtime
        .control(session.session_id());
    let mailbox = matches!(mode, SendInputMode::Mailbox(_));
    if !mailbox {
        control
            .ensure_agent_in_session(receiver)
            .await
            .map_err(|err| collab_agent_error(receiver, err))?;
    }
    let residency_pin = if !mailbox
        && control.get_agent_metadata(receiver).is_some()
        && session.multi_agent_version() == Some(MultiAgentVersion::V2)
    {
        let resume_config =
            build_agent_resume_config(turn.as_ref()).map_err(FunctionCallError::RespondToModel)?;
        control
            .ensure_v2_agent_loaded(resume_config, receiver, /*parent*/ None)
            .await
            .map_err(|err| collab_agent_error(receiver, err))?
    } else {
        None
    };
    let thread = if mailbox {
        None
    } else {
        Some(
            control
                .owned_live_thread(receiver)
                .await
                .map_err(|err| collab_agent_error(receiver, err))?,
        )
    };
    let agent = control
        .get_agent_presentation_ref(receiver)
        .await
        .map_err(|err| collab_agent_error(receiver, err))?;
    let mode = match mode {
        SendInputMode::Default => {
            let final_response = if control
                .is_live_agent_descendant(receiver, session.thread_id)
                .await
                .map_err(|err| collab_agent_error(receiver, err))?
            {
                FinalResponseObservation::None
            } else {
                FinalResponseObservation::Passive
            };
            SendInputMode::Response(ResponseObservationPolicy::from_parts(
                /*commentary*/ false,
                final_response,
            ))
        }
        SendInputMode::Response(_) | SendInputMode::Mailbox(_) => mode,
    };
    if interrupt {
        let Some(thread) = &thread else {
            return Err(FunctionCallError::RespondToModel(
                "mailbox input cannot interrupt a receiver; omit interrupt when using w:z"
                    .to_string(),
            ));
        };
        if !control
            .is_live_agent_descendant(session.thread_id, receiver)
            .await
            .map_err(|err| collab_agent_error(receiver, err))?
        {
            return Err(FunctionCallError::RespondToModel(
                "an agent can interrupt only its descendants, not its parent or peers".to_string(),
            ));
        }
        control
            .interrupt_thread(thread, Op::Interrupt)
            .await
            .map_err(|err| collab_agent_error(receiver, err))?;
    }
    Ok(PreparedReceiver {
        agent,
        thread,
        mode,
        _residency_pin: residency_pin,
    })
}

pub(super) struct RecipientInput<'a> {
    pub(super) receiver: &'a PreparedReceiver,
    pub(super) call_id: &'a str,
    pub(super) batch_id: Option<&'a str>,
    pub(super) items: Vec<UserInput>,
}

pub(super) async fn admit_input(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    input: RecipientInput<'_>,
) -> (
    Result<SendInputResult, FunctionCallError>,
    Option<AgentStatus>,
) {
    let RecipientInput {
        receiver,
        call_id,
        batch_id,
        items,
    } = input;
    let mode = receiver.mode;
    let receiver_id = receiver.agent.thread_id;
    let control = session
        .services
        .local_agent_runtime
        .control(session.session_id());
    let response_observation = mode.response_observation();
    let start_options = crate::TurnStartOptions {
        parent_turn_id: Some(turn.sub_id.clone()),
        root_turn_id: turn.turn_metadata_state.root_turn_id(),
        turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
        cyber_access_program: turn.cyber_access_program,
        ..Default::default()
    };
    let mut result = async {
        let Some(thread) = &receiver.thread else {
            let SendInputMode::Mailbox(subscription) = mode else {
                return Err(CodexErr::ThreadNotFound(receiver_id));
            };
            let subscription = match subscription {
                WakeEventMailboxSubscription::None => MailboxFinalSubscriptionRequest::None,
                WakeEventMailboxSubscription::Wake => MailboxFinalSubscriptionRequest::Wake,
            };
            return control
                .accept_mailbox_agent_input_with_batch(
                    AgentModelInputOrigin {
                        sender: session.presentation_id(),
                        sender_turn_id: turn.sub_id.clone(),
                    },
                    call_id,
                    receiver_id,
                    items,
                    subscription,
                    batch_id,
                )
                .await
                .map(|accepted| SendInputResult {
                    submission_id: accepted.id,
                    status: SendInputAdmissionStatus::MailboxAccepted,
                    hint: None,
                });
        };
        let target = AgentInputTarget::Exact(thread.session.presentation_id());
        let input = control
            .attribute_model_input(
                session.presentation_id(),
                receiver_id,
                &turn.sub_id,
                batch_id,
                items,
            )
            .await?;
        if response_observation.queue_input() {
            control
                .queue_input_observing_response(QueuedInputObservationParams {
                    target,
                    input,
                    start_options,
                    observer: session.presentation_id(),
                    response_observation,
                    task_preview: None,
                    authored_selector: None,
                })
                .await
                .map(|submission| SendInputResult {
                    submission_id: submission.queue_id.to_string(),
                    status: SendInputAdmissionStatus::Queued,
                    hint: None,
                })
        } else {
            control
                .send_agent_input_observing_response(
                    target,
                    input,
                    start_options,
                    session.presentation_id(),
                    response_observation,
                )
                .await
                .and_then(ResponseObservationSubmission::into_strict_result)
                .map(|submission_id| SendInputResult {
                    submission_id,
                    status: SendInputAdmissionStatus::Submitted,
                    hint: None,
                })
        }
    }
    .await;
    let status = if let Some(thread) = &receiver.thread {
        Some(
            if result.as_ref().is_err_and(|err| {
                matches!(
                    err.details(),
                    CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                )
            }) {
                AgentStatus::NotFound
            } else {
                thread.agent_status().await
            },
        )
    } else {
        if let Ok(result) = &mut result
            && matches!(control.get_status(receiver_id).await, AgentStatus::NotFound)
        {
            result.hint =
                Some("Mail saved; receiver not loaded. Use resume_agent first.".to_string());
        }
        None
    };
    let result = result.map_err(|err| {
        if matches!(mode, SendInputMode::Mailbox(_))
            && let CodexErrorDetails::UnsupportedOperation(message) = err.details()
        {
            FunctionCallError::RespondToModel(message.clone())
        } else {
            collab_agent_error(receiver_id, err)
        }
    });
    (result, status)
}

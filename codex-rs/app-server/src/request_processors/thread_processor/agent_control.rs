//! Typed user-authored agent lifecycle requests and source-side audit persistence.

use super::*;
use crate::request_processors::turn_processor::validate_user_input_image_urls;
use codex_app_server_protocol::AgentForkMode;
use codex_core::UserAgentRuntime;
use codex_core::UserAgentSpawnOptions;
use conversion::agent_control_error;
use conversion::agent_final_response_handling;
use conversion::agent_input_outcome;
use conversion::agent_observation_binding;
use conversion::agent_reply_route_mode;
use conversion::agent_response_handling;
use conversion::observation_mode_final_response_handling;
use conversion::user_agent_control_item;
use conversion::user_agent_final_response_handling;
use conversion::user_agent_reply_route_mode;
use conversion::user_agent_response_handling;

pub(super) mod conversion;

impl ThreadRequestProcessor {
    async fn try_attach_user_agent_listener(
        &self,
        thread_id: ThreadId,
        runtime: &UserAgentRuntime,
        connection_id: ConnectionId,
    ) {
        let Some(thread) = runtime.upgrade() else {
            return;
        };
        self.try_attach_thread_listener(thread_id, thread, vec![connection_id])
            .await;
    }

    pub(super) async fn agent_control_response_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: AgentControlParams,
    ) -> Result<AgentControlResponse, JSONRPCErrorError> {
        let AgentControlParams {
            source_thread_id,
            authored_selector,
            action,
        } = params;
        let source_thread_id = ThreadId::from_string(&source_thread_id)
            .map_err(|err| invalid_request(format!("invalid source thread id: {err}")))?;
        let source_thread = self
            .thread_manager
            .get_thread(source_thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {source_thread_id}")))?;
        super::super::thread_input::ensure_direct_input_allowed(source_thread.as_ref()).await?;
        let mut audit_item = user_agent_control_item(&action, authored_selector.as_deref());
        if let Some(target) = agent_control_action_target(&action) {
            audit_item.target_thread_id =
                source_thread.resolve_user_agent_target(target).await.ok();
        }
        let operation = async {
            match action {
                AgentControlAction::Spawn {
                    task,
                    role,
                    model,
                    reasoning_effort,
                    input,
                    fork_mode,
                    response_handling,
                } => {
                    let input = input
                        .map(|input| {
                            validate_user_input_image_urls(&input)?;
                            validate_v2_input_limit(&input)?;
                            Ok(input.into_iter().map(V2UserInput::into_core).collect())
                        })
                        .transpose()?;
                    let fork_mode = match fork_mode {
                        AgentForkMode::None => UserAgentForkMode::None,
                        AgentForkMode::All => UserAgentForkMode::All,
                        AgentForkMode::LastNTurns { turns } => {
                            let turns = usize::try_from(turns).map_err(|_| {
                                invalid_request("agent fork turn count exceeds platform limits")
                            })?;
                            if turns == 0 {
                                return Err(invalid_request(
                                    "last-N agent forks require a positive turn count",
                                ));
                            }
                            UserAgentForkMode::LastNTurns(turns)
                        }
                    };
                    let response_handling = response_handling
                        .map(user_agent_response_handling)
                        .unwrap_or_default();
                    let result = source_thread
                        .spawn_agent(UserAgentSpawnOptions {
                            task,
                            role,
                            model,
                            reasoning_effort,
                            input,
                            fork_mode,
                            response_handling,
                        })
                        .await
                        .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        result.target_thread_id,
                        &result.runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(result.target_thread_id);
                    audit_item.agent_ref = result.agent_ref;
                    audit_item.nickname = result.nickname.clone();
                    audit_item.task_path = result.task_path.clone();
                    audit_item.error = result.post_admission_warning.clone();
                    Ok(AgentControlOutcome::Spawned {
                        target_thread_id: result.target_thread_id.to_string(),
                        agent_ref: result.agent_ref.map(|agent_ref| agent_ref.to_string()),
                        nickname: result.nickname,
                        input_outcome: result.input_outcome.map(agent_input_outcome),
                        task_path: result.task_path,
                        post_admission_warning: result.post_admission_warning,
                    })
                }
                AgentControlAction::Prompt {
                    target,
                    input,
                    response_handling,
                } => {
                    validate_user_input_image_urls(&input)?;
                    validate_v2_input_limit(&input)?;
                    let input = input.into_iter().map(V2UserInput::into_core).collect();
                    let response_handling = response_handling
                        .map(user_agent_response_handling)
                        .unwrap_or_default();
                    let result = source_thread
                        .prompt_live_agent(&target, input, response_handling)
                        .await
                        .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        result.target_thread_id,
                        &result.runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(result.target_thread_id);
                    audit_item.resumed_target = result.resumed_target;
                    audit_item.error = result.post_admission_warning.clone();
                    Ok(AgentControlOutcome::Prompted {
                        target_thread_id: result.target_thread_id.to_string(),
                        submission_id: result.submission_id,
                        input_outcome: agent_input_outcome(result.input_outcome),
                        post_admission_warning: result.post_admission_warning,
                    })
                }
                AgentControlAction::QueuedPrompt {
                    target,
                    input,
                    response_handling,
                } => {
                    validate_user_input_image_urls(&input)?;
                    validate_v2_input_limit(&input)?;
                    let input = input.into_iter().map(V2UserInput::into_core).collect();
                    let response_handling = response_handling
                        .map(user_agent_response_handling)
                        .unwrap_or_default();
                    let result = source_thread
                        .queue_agent_prompt(&target, input, response_handling)
                        .await
                        .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        result.target_thread_id,
                        &result.runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(result.target_thread_id);
                    audit_item.resumed_target = result.resumed_target;
                    audit_item.error = result.post_admission_warning.clone();
                    Ok(AgentControlOutcome::Prompted {
                        target_thread_id: result.target_thread_id.to_string(),
                        submission_id: result.submission_id,
                        input_outcome: agent_input_outcome(result.input_outcome),
                        post_admission_warning: result.post_admission_warning,
                    })
                }
                AgentControlAction::ReservedPrompt { target, input } => {
                    validate_user_input_image_urls(&input)?;
                    validate_v2_input_limit(&input)?;
                    let input = input.into_iter().map(V2UserInput::into_core).collect();
                    let result = source_thread
                        .prompt_live_agent_using_reserved_response(&target, input)
                        .await
                        .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        result.target_thread_id,
                        &result.runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(result.target_thread_id);
                    conversion::apply_agent_control_response_handling(
                        &mut audit_item,
                        Some(agent_response_handling(result.response_handling)),
                        /*queued*/ false,
                    );
                    audit_item.error = result.post_admission_warning.clone();
                    Ok(AgentControlOutcome::ReservedPrompted {
                        target_thread_id: result.target_thread_id.to_string(),
                        submission_id: result.submission_id,
                        input_outcome: agent_input_outcome(result.input_outcome),
                        turn_id: result.target_turn_id,
                        post_admission_warning: result.post_admission_warning,
                    })
                }
                AgentControlAction::Resume {
                    task,
                    target,
                    response_handling,
                } => {
                    let response_handling = response_handling
                        .map(user_agent_response_handling)
                        .unwrap_or_default();
                    let result = source_thread
                        .resume_agent(&target, task, response_handling)
                        .await
                        .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        result.target_thread_id,
                        &result.runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(result.target_thread_id);
                    if let Some(ownership_transfer) = result.ownership_transfer {
                        audit_item.previous_owner_session_id =
                            ownership_transfer.previous_session_id;
                        audit_item.new_owner_session_id = Some(ownership_transfer.new_session_id);
                        audit_item.task_path_mapping = ownership_transfer
                            .task_path_mapping
                            .into_iter()
                            .map(|mapping| codex_protocol::AgentTaskPathMapping {
                                thread_id: mapping.thread_id,
                                previous_task_path: mapping.previous_task_path,
                                task_path: mapping.task_path,
                            })
                            .collect();
                    }
                    audit_item.task_path = result.task_path.clone();
                    audit_item.error = result.post_commit_warning.clone();
                    Ok(AgentControlOutcome::Resumed {
                        target_thread_id: result.target_thread_id.to_string(),
                        agent_ref: result.agent_ref.map(|agent_ref| agent_ref.to_string()),
                        nickname: result.nickname,
                        task_path: result.task_path,
                        task_path_mapping: audit_item
                            .task_path_mapping
                            .iter()
                            .cloned()
                            .map(Into::into)
                            .collect(),
                        observation_binding: result
                            .observation_binding
                            .map(agent_observation_binding),
                        post_commit_warning: result.post_commit_warning,
                    })
                }
                AgentControlAction::Interrupt {
                    target,
                    input,
                    response_handling,
                } => {
                    if input.is_none() && response_handling.is_some() {
                        return Err(invalid_request(
                            "responseHandling requires an interrupt follow-up input",
                        ));
                    }
                    let follow_up = input
                        .map(|input| {
                            validate_user_input_image_urls(&input)?;
                            validate_v2_input_limit(&input)?;
                            let input = input.into_iter().map(V2UserInput::into_core).collect();
                            let response_handling = response_handling
                                .map(user_agent_response_handling)
                                .unwrap_or_default();
                            Ok((input, response_handling))
                        })
                        .transpose()?;
                    let (target_thread_id, result, runtime) = source_thread
                        .interrupt_agent_with_runtime(&target, follow_up)
                        .await
                        .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        target_thread_id,
                        &runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(target_thread_id);
                    audit_item.error = result
                        .as_ref()
                        .and_then(|result| result.post_admission_warning.clone());
                    Ok(AgentControlOutcome::Interrupted {
                        target_thread_id: target_thread_id.to_string(),
                        submission_id: result.as_ref().map(|result| result.submission_id.clone()),
                        input_outcome: result
                            .as_ref()
                            .map(|result| agent_input_outcome(result.input_outcome)),
                        post_admission_warning: result
                            .and_then(|result| result.post_admission_warning),
                    })
                }
                AgentControlAction::Close {
                    target,
                    response_handling,
                } => {
                    let response_handling = response_handling
                        .map(user_agent_response_handling)
                        .unwrap_or_default();
                    let target_thread_id = source_thread
                        .close_agent(&target, response_handling)
                        .await
                        .map_err(agent_control_error)?;
                    audit_item.target_thread_id = Some(target_thread_id);
                    Ok(AgentControlOutcome::Closed {
                        target_thread_id: target_thread_id.to_string(),
                    })
                }
                AgentControlAction::Observe {
                    target,
                    response_handling,
                } => {
                    let response_handling = user_agent_final_response_handling(response_handling);
                    let (target_thread_id, previous_response_handling, binding, runtime) =
                        source_thread
                            .observe_agent_with_runtime(&target, response_handling)
                            .await
                            .map_err(agent_control_error)?;
                    self.try_attach_user_agent_listener(
                        target_thread_id,
                        &runtime,
                        request_id.connection_id,
                    )
                    .await;
                    audit_item.target_thread_id = Some(target_thread_id);
                    Ok(AgentControlOutcome::Observed {
                        target_thread_id: target_thread_id.to_string(),
                        previous_response_handling: agent_final_response_handling(
                            previous_response_handling,
                        ),
                        response_handling: observation_mode_final_response_handling(
                            response_handling,
                        ),
                        binding: agent_observation_binding(binding),
                    })
                }
                AgentControlAction::SubtreeMessaging { mode } => {
                    let previous = source_thread
                        .set_agent_subtree_messaging(user_agent_reply_route_mode(mode))
                        .await
                        .map_err(agent_control_error)?;
                    audit_item.target_thread_id = Some(source_thread_id);
                    audit_item.authored_selector = Some("all".into());
                    Ok(AgentControlOutcome::SubtreeMessagingChanged {
                        root_thread_id: source_thread_id.to_string(),
                        previous_mode: previous.map(agent_reply_route_mode),
                        mode,
                    })
                }
                AgentControlAction::ReplyRoute {
                    target,
                    recipient,
                    mode,
                } => {
                    let core_mode = user_agent_reply_route_mode(mode);
                    let (target_thread_id, recipient_thread_id, previous_mode) = source_thread
                        .set_agent_reply_route(&target, recipient.as_deref(), core_mode)
                        .await
                        .map_err(|err| {
                            if matches!(err.details(), CodexErrorDetails::Fatal(_)) {
                                audit_item.status = CoreUserAgentControlStatus::Unknown;
                            }
                            agent_control_error(err)
                        })?;
                    self.try_attach_thread_listener(
                        target_thread_id,
                        vec![request_id.connection_id],
                    )
                    .await;
                    audit_item.target_thread_id = Some(target_thread_id);
                    audit_item.reply_recipient_thread_id = Some(recipient_thread_id);
                    Ok(AgentControlOutcome::ReplyRouteChanged {
                        target_thread_id: target_thread_id.to_string(),
                        recipient_thread_id: recipient_thread_id.to_string(),
                        previous_mode: previous_mode.map(agent_reply_route_mode),
                        mode,
                    })
                }
            }
        }
        .await;

        match operation {
            Ok(outcome) => {
                audit_item.input_outcome = match &outcome {
                    AgentControlOutcome::Spawned { input_outcome, .. } => {
                        input_outcome.map(|outcome| match outcome {
                            AgentInputOutcome::Queued => CoreUserAgentInputOutcome::Queued,
                            AgentInputOutcome::Admitted => CoreUserAgentInputOutcome::Admitted,
                            AgentInputOutcome::Unknown => CoreUserAgentInputOutcome::Unknown,
                        })
                    }
                    AgentControlOutcome::Prompted { input_outcome, .. }
                    | AgentControlOutcome::ReservedPrompted { input_outcome, .. } => {
                        Some(match input_outcome {
                            AgentInputOutcome::Queued => CoreUserAgentInputOutcome::Queued,
                            AgentInputOutcome::Admitted => CoreUserAgentInputOutcome::Admitted,
                            AgentInputOutcome::Unknown => CoreUserAgentInputOutcome::Unknown,
                        })
                    }
                    AgentControlOutcome::Interrupted { input_outcome, .. } => {
                        input_outcome.map(|outcome| match outcome {
                            AgentInputOutcome::Queued => CoreUserAgentInputOutcome::Queued,
                            AgentInputOutcome::Admitted => CoreUserAgentInputOutcome::Admitted,
                            AgentInputOutcome::Unknown => CoreUserAgentInputOutcome::Unknown,
                        })
                    }
                    AgentControlOutcome::Resumed { .. }
                    | AgentControlOutcome::Closed { .. }
                    | AgentControlOutcome::Observed { .. }
                    | AgentControlOutcome::ReplyRouteChanged { .. }
                    | AgentControlOutcome::SubtreeMessagingChanged { .. } => None,
                };
                if matches!(
                    &outcome,
                    AgentControlOutcome::Spawned {
                        input_outcome: Some(AgentInputOutcome::Unknown),
                        ..
                    } | AgentControlOutcome::Prompted {
                        input_outcome: AgentInputOutcome::Unknown,
                        ..
                    } | AgentControlOutcome::ReservedPrompted {
                        input_outcome: AgentInputOutcome::Unknown,
                        ..
                    } | AgentControlOutcome::Interrupted {
                        input_outcome: Some(AgentInputOutcome::Unknown),
                        ..
                    }
                ) {
                    audit_item.status = CoreUserAgentControlStatus::Unknown;
                }
                if let Some(target_thread_id) = audit_item.target_thread_id {
                    if let Some(state_db) = self.state_db.as_ref() {
                        match state_db
                            .find_current_agent_alias_by_thread(target_thread_id)
                            .await
                        {
                            Ok(Some(alias)) => {
                                audit_item.agent_ref = Some(alias.agent_ref);
                                audit_item.nickname = alias.nickname.or(audit_item.nickname);
                                audit_item.task_path = audit_item.task_path.or(alias.task_path);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                warn!(
                                    "failed to enrich user agent control audit alias for \
                                     {target_thread_id}: {err}"
                                );
                            }
                        }
                    }
                    if let Ok(target) = self
                        .read_thread_view(target_thread_id, /*include_turns*/ false)
                        .await
                    {
                        audit_item.nickname = audit_item.nickname.or(target.agent_nickname);
                        audit_item.role = audit_item.role.or(target.agent_role);
                    }
                }

                let audit_warning = source_thread
                    .record_user_agent_control(audit_item)
                    .await
                    .err()
                    .map(|err| {
                        format!(
                            "agent control succeeded, but its source audit record could not be \
                             persisted: {err}"
                        )
                    });
                Ok(AgentControlResponse {
                    outcome,
                    audit_warning,
                })
            }
            Err(error) => {
                if audit_item.status != CoreUserAgentControlStatus::Unknown {
                    audit_item.status = CoreUserAgentControlStatus::Failed;
                }
                audit_item.error = Some(error.message.clone());
                if let Err(audit_error) = source_thread.record_user_agent_control(audit_item).await
                {
                    warn!(
                        "failed to persist rejected user agent control audit record for \
                         {source_thread_id}: {audit_error}"
                    );
                }
                Err(error)
            }
        }
    }
}

fn agent_control_action_target(action: &AgentControlAction) -> Option<&str> {
    match action {
        AgentControlAction::Spawn { .. } | AgentControlAction::SubtreeMessaging { .. } => None,
        AgentControlAction::Prompt { target, .. }
        | AgentControlAction::ReservedPrompt { target, .. }
        | AgentControlAction::QueuedPrompt { target, .. }
        | AgentControlAction::Resume { target, .. }
        | AgentControlAction::Interrupt { target, .. }
        | AgentControlAction::Close { target, .. }
        | AgentControlAction::Observe { target, .. }
        | AgentControlAction::ReplyRoute { target, .. } => Some(target),
    }
}

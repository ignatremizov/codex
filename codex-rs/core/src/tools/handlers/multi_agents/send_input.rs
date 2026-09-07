use super::*;
use crate::agent::agent_resolver::resolve_controlled_v1_agent_target;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::control::AgentInputTarget;
use crate::agent::control::QueuedInputObservationParams;
use crate::agent::control::render_client_input_preview;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::tools::handlers::multi_agents_spec::create_send_input_tool_v1;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::Op;
use codex_tools::ToolSpec;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, "send_input")
    }

    fn spec(&self) -> ToolSpec {
        create_send_input_tool_v1()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        multi_agent_tool_search_info(
            "send_input send message existing agent subagent follow up interrupt redirect queue target",
            self.spec(),
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl Handler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            turn,
            payload,
            call_id,
            ..
        } = invocation;
        let arguments = function_arguments(payload)?;
        let args: SendInputArgs = parse_arguments(&arguments)?;
        let input_items = parse_collab_input(args.message, args.items)?;
        let receiver_thread_id = resolve_controlled_v1_agent_target(&session, &args.target).await?;
        if receiver_thread_id == session.thread_id {
            return Err(FunctionCallError::RespondToModel(
                "an agent cannot send input to itself; continue the current turn directly"
                    .to_string(),
            ));
        }
        let prompt = render_client_input_preview(&input_items);
        let local_agent_control = session
            .services
            .local_agent_runtime
            .control(session.session_id());
        let receiver_agent = local_agent_control.get_agent_metadata(receiver_thread_id);
        local_agent_control
            .ensure_agent_in_session(receiver_thread_id)
            .await
            .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
        let residency_pin = if receiver_agent.is_some()
            && session.multi_agent_version() == Some(MultiAgentVersion::V2)
        {
            let resume_config = build_agent_resume_config(turn.as_ref())
                .map_err(FunctionCallError::RespondToModel)?;
            local_agent_control
                .ensure_v2_agent_loaded(resume_config, receiver_thread_id, /*parent*/ None)
                .await
                .map_err(|err| collab_agent_error(receiver_thread_id, err))?
        } else {
            None
        };
        let thread = local_agent_control
            .owned_live_thread(receiver_thread_id)
            .await
            .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
        let receiver_agent = local_agent_control
            .get_agent_metadata(receiver_thread_id)
            .unwrap_or_default();
        let sends_to_descendant = session
            .services
            .local_agent_runtime
            .list_live_agent_subtree_thread_ids(session.thread_id)
            .await
            .map_err(|err| collab_agent_error(receiver_thread_id, err))?
            .contains(&receiver_thread_id);
        if args.interrupt && !sends_to_descendant {
            return Err(FunctionCallError::RespondToModel(
                "an agent reply route authorizes input, not interruption of its parent or peer"
                    .to_string(),
            ));
        }
        local_agent_control
            .ensure_scoped_reply_route_supported(&thread, args.w)
            .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
        if args.interrupt {
            local_agent_control
                .interrupt_thread(&thread, Op::Interrupt)
                .await
                .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
        }
        session
            .emit_turn_item_started(
                &turn,
                &TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                    id: call_id.to_string(),
                    tool: CollabAgentTool::SendInput,
                    status: CollabAgentToolCallStatus::InProgress,
                    observe_commentary: Some(args.w.commentary()),
                    wake_on_completion: args.w.wake_on_completion_item_value(),
                    target_messages: Some(args.w.target_messages()),
                    queue_input: Some(args.w.queue_input()),
                    deadline_at_ms: None,
                    sender_thread_id: session.thread_id,
                    receiver_thread_ids: vec![receiver_thread_id],
                    receiver_agents: Vec::new(),
                    prompt: Some(prompt.clone()),
                    model: None,
                    reasoning_effort: None,
                    agents_states: Default::default(),
                    completion_presentation_agent_ids: None,
                }),
            )
            .await;
        let start_options = crate::TurnStartOptions {
            parent_turn_id: Some(turn.sub_id.clone()),
            root_turn_id: turn.turn_metadata_state.root_turn_id(),
            turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
            cyber_access_program: turn.cyber_access_program,
            ..Default::default()
        };
        let target = AgentInputTarget::Exact(thread.session.presentation_id());
        let result = async {
            if sends_to_descendant {
                let input = local_agent_control
                    .attribute_model_input(
                        session.presentation_id(),
                        receiver_thread_id,
                        &turn.sub_id,
                        input_items,
                    )
                    .await?;
                if args.w.queue_input() {
                    local_agent_control
                        .queue_input_observing_response(QueuedInputObservationParams {
                            target,
                            input,
                            start_options,
                            observer: session.presentation_id(),
                            response_observation: args.w,
                            task_preview: None,
                            authored_selector: None,
                        })
                        .await
                        .map(|submission| SendInputResult {
                            submission_id: submission.queue_id.to_string(),
                        })
                } else {
                    local_agent_control
                        .send_agent_input_observing_response(
                            target,
                            input,
                            start_options,
                            session.presentation_id(),
                            args.w,
                        )
                        .await
                        .and_then(|submission| submission.into_strict_result())
                        .map(|submission_id| SendInputResult { submission_id })
                }
            } else if args.w.queue_input() {
                local_agent_control
                    .queue_scoped_agent_input_observing_response(
                        session.presentation_id(),
                        &turn.sub_id,
                        target,
                        input_items,
                        start_options,
                        args.w,
                    )
                    .await
                    .map(|submission| SendInputResult {
                        submission_id: submission.queue_id.to_string(),
                    })
            } else {
                local_agent_control
                    .send_scoped_agent_input_observing_response(
                        session.presentation_id(),
                        &turn.sub_id,
                        target,
                        input_items,
                        start_options,
                        args.w,
                    )
                    .await
                    .map(|submission_id| SendInputResult { submission_id })
            }
        }
        .await;
        let status = if result.as_ref().is_err_and(|err| {
            matches!(
                err.details(),
                CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
            )
        }) {
            AgentStatus::NotFound
        } else {
            thread.agent_status().await
        };
        drop(residency_pin);
        let tool_call_status = if result.is_ok() {
            collab_tool_call_status(&status, Some(receiver_thread_id))
        } else {
            CollabAgentToolCallStatus::Failed
        };
        session
            .emit_turn_item_completed(
                &turn,
                TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                    id: call_id.into(),
                    tool: CollabAgentTool::SendInput,
                    status: tool_call_status,
                    observe_commentary: Some(args.w.commentary()),
                    wake_on_completion: args.w.wake_on_completion_item_value(),
                    target_messages: Some(args.w.target_messages()),
                    queue_input: Some(args.w.queue_input()),
                    deadline_at_ms: None,
                    sender_thread_id: session.thread_id,
                    receiver_thread_ids: vec![receiver_thread_id],
                    receiver_agents: vec![CollabAgentRef {
                        thread_id: receiver_thread_id,
                        agent_nickname: receiver_agent.agent_nickname,
                        agent_role: receiver_agent.agent_role,
                    }],
                    prompt: Some(prompt),
                    model: None,
                    reasoning_effort: None,
                    agents_states: [(receiver_thread_id, status)].into_iter().collect(),
                    completion_presentation_agent_ids: None,
                }),
            )
            .await;
        Ok(boxed_tool_output(result.map_err(|err| {
            collab_agent_error(receiver_thread_id, err)
        })?))
    }
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
struct SendInputArgs {
    target: String,
    message: Option<String>,
    items: Option<Vec<UserInput>>,
    #[serde(default)]
    interrupt: bool,
    #[serde(default)]
    w: ResponseObservationPolicy,
}

#[derive(Debug, Serialize)]
pub(crate) struct SendInputResult {
    submission_id: String,
}

impl ToolOutput for SendInputResult {
    fn log_output(&self) -> String {
        tool_output_json_text(self, "send_input")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), "send_input")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        tool_output_code_mode_result(self, "send_input")
    }
}

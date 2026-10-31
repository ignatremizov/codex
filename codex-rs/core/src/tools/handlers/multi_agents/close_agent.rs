use super::*;
use crate::agent::agent_resolver::resolve_controlled_v1_agent_target;
use crate::agent::agent_resolver::resolve_resumable_v1_agent_target;
use crate::agent::control::CloseAgentResponseDisposition;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::tools::handlers::multi_agents_spec::create_close_agent_tool_v1;
use codex_otel::SubagentStopAction;
use codex_protocol::CollabAgentLifecycle;
use codex_protocol::CollabAgentLifecycleAction;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::MultiAgentVersion;
use codex_tools::ToolSpec;
use std::sync::Arc;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, "close_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_close_agent_tool_v1()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        multi_agent_tool_search_info(
            "close_agent close shutdown stop agent subagent thread status target",
            self.spec(),
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { handle_close_agent(invocation).await.map(boxed_tool_output) })
    }
}

async fn handle_close_agent(
    invocation: ToolInvocation,
) -> Result<CloseAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        turn,
        payload,
        call_id,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: CloseAgentArgs = parse_arguments(&arguments)?;
    if args.detach && args.w.is_some() {
        return Err(FunctionCallError::RespondToModel(
            "close_agent detach does not accept response replay flags".into(),
        ));
    }
    let requested_response_observation = args.w;
    let response_observation = requested_response_observation.unwrap_or_default();
    let observe_commentary = requested_response_observation.map(|_| false);
    let wake_on_completion = requested_response_observation
        .and_then(ResponseObservationPolicy::wake_on_completion_item_value);
    let target_messages = requested_response_observation.map(|_| false);
    let queue_input = requested_response_observation.map(ResponseObservationPolicy::queue_input);
    let agent_id = if args.detach {
        resolve_controlled_v1_agent_target(&session, &args.target).await?
    } else {
        resolve_resumable_v1_agent_target(&session, &args.target).await?
    };
    if agent_id == session.thread_id {
        return Err(FunctionCallError::RespondToModel(
            "an agent cannot close itself; return your result instead".to_string(),
        ));
    }
    if agent_id == ThreadId::from(session.session_id()) {
        return Err(FunctionCallError::RespondToModel(
            "a child agent cannot close Main".to_string(),
        ));
    }
    let local_agent_control = session
        .services
        .local_agent_runtime
        .control(session.session_id());
    let receiver_agent = local_agent_control.get_agent_metadata(agent_id);
    let owner = if receiver_agent.is_some() {
        local_agent_control
            .resolve_agent_session_id(agent_id, /*resumed_meta*/ None)
            .await
    } else {
        local_agent_control
            .owned_live_thread(agent_id)
            .await
            .map(|thread| Some(thread.session.session_id()))
    }
    .map_err(|err| collab_agent_error(agent_id, err))?;
    let close_unloaded = owner.is_none() && receiver_agent.is_some();
    if owner != Some(session.session_id()) && !close_unloaded {
        let error = CodexErr::ThreadNotFound(agent_id);
        return Err(collab_agent_error(agent_id, error));
    }
    let receiver_agent = receiver_agent.unwrap_or_default();
    if args.detach {
        let previous_status = local_agent_control.get_status(agent_id).await;
        let receiver_agent = local_agent_control
            .get_agent_presentation_ref(agent_id)
            .await
            .map_err(|err| collab_agent_error(agent_id, err))?;
        let mut item = CollabAgentToolCallItem {
            lifecycle: Some(CollabAgentLifecycle {
                action: CollabAgentLifecycleAction::Detach,
                root_thread_id: ThreadId::from(session.session_id()),
            }),
            id: call_id.into(),
            tool: CollabAgentTool::CloseAgent,
            status: CollabAgentToolCallStatus::InProgress,
            observe_commentary: None,
            wake_on_completion: None,
            target_messages: None,
            queue_input: None,
            input_batch: None,
            mailbox_input: None,
            deadline_at_ms: None,
            sender_thread_id: session.thread_id,
            receiver_thread_ids: vec![agent_id],
            receiver_agents: vec![receiver_agent],
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states: Default::default(),
            completion_presentation_agent_ids: None,
        };
        session
            .emit_turn_item_started(&turn, &TurnItem::CollabAgentToolCall(item.clone()))
            .await;
        let result = local_agent_control
            .detach_agent(session.thread_id, agent_id)
            .await
            .map_err(|error| collab_agent_error(agent_id, error));
        item.status = if result.is_ok() {
            CollabAgentToolCallStatus::Completed
        } else {
            CollabAgentToolCallStatus::Failed
        };
        item.agents_states = [(
            agent_id,
            if result.is_ok() {
                AgentStatus::Shutdown
            } else {
                previous_status.clone()
            },
        )]
        .into_iter()
        .collect();
        session
            .emit_turn_item_completed(&turn, TurnItem::CollabAgentToolCall(item))
            .await;
        let detached = result?;
        return Ok(CloseAgentResult {
            previous_status,
            response_delivery: CloseAgentResponseDisposition::NotApplicable,
            detached: Some(DetachedAgentResult {
                thread_id: agent_id,
                previous_root_thread_id: detached.previous_root_thread_id,
                unloaded_thread_ids: detached.unloaded_thread_ids,
            }),
        });
    }
    let close_response = local_agent_control
        .prepare_close_agent_response(Arc::clone(&session), MultiAgentVersion::V1, agent_id)
        .await
        .map_err(|error| collab_agent_error(agent_id, error))?;
    session
        .emit_turn_item_started(
            &turn,
            &TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                lifecycle: None,
                id: call_id.to_string(),
                tool: CollabAgentTool::CloseAgent,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary,
                wake_on_completion,
                target_messages,
                queue_input,
                input_batch: None,
                mailbox_input: None,
                deadline_at_ms: None,
                sender_thread_id: session.thread_id,
                receiver_thread_ids: vec![agent_id],
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: Default::default(),
                completion_presentation_agent_ids: None,
            }),
        )
        .await;
    // A descendant error can follow partial shutdown. Preserve the pre-call status on error,
    // but use the lifecycle-captured exact terminal on a successful close.
    let status = local_agent_control.get_status(agent_id).await;
    let result = local_agent_control
        .close_agent_with_snapshot(agent_id)
        .await
        .map_err(|error| collab_agent_error(agent_id, error));
    let receiver_agent = result
        .as_ref()
        .map_or(receiver_agent, |(snapshot, _)| snapshot.metadata().clone());
    if let Ok((snapshot, _)) = &result
        && snapshot.metadata().agent_id.is_some()
    {
        turn.session_telemetry.record_multi_agent_stop_accepted(
            session.session_id(),
            agent_id,
            &call_id,
            SubagentStopAction::Close,
            snapshot.status(),
        );
    }
    let completed_status = result
        .as_ref()
        .map(|(_, closed)| closed.previous_status.clone())
        .unwrap_or(status);
    session
        .emit_turn_item_completed(
            &turn,
            TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                lifecycle: None,
                id: call_id.into(),
                tool: CollabAgentTool::CloseAgent,
                status: collab_tool_call_status(&completed_status, Some(agent_id)),
                observe_commentary,
                wake_on_completion,
                target_messages,
                queue_input,
                input_batch: None,
                mailbox_input: None,
                deadline_at_ms: None,
                sender_thread_id: session.thread_id,
                receiver_thread_ids: vec![agent_id],
                receiver_agents: vec![CollabAgentRef {
                    thread_id: agent_id,
                    agent_ref: None,
                    task_path: None,
                    agent_nickname: receiver_agent.agent_nickname,
                    agent_role: receiver_agent.agent_role,
                }],
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: [(agent_id, completed_status.clone())].into_iter().collect(),
                completion_presentation_agent_ids: None,
            }),
        )
        .await;
    let (_, closed) = result?;
    let response_delivery = close_response
        .deliver(&closed, response_observation)
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "agent {agent_id} was closed, but completion delivery failed: {error}; \
                 do not automatically retry close or response delivery"
            ))
        })?;
    let previous_status = status_for_close_output(&closed.previous_status, response_delivery);

    Ok(CloseAgentResult {
        previous_status,
        response_delivery,
        detached: None,
    })
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct CloseAgentResult {
    pub(crate) previous_status: AgentStatus,
    pub(crate) response_delivery: CloseAgentResponseDisposition,
    #[serde(skip_serializing_if = "Option::is_none")]
    detached: Option<DetachedAgentResult>,
}

#[derive(Debug, Deserialize, Serialize)]
struct DetachedAgentResult {
    thread_id: ThreadId,
    previous_root_thread_id: ThreadId,
    unloaded_thread_ids: Vec<ThreadId>,
}

impl ToolOutput for CloseAgentResult {
    fn log_output(&self) -> String {
        tool_output_json_text(self, "close_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), "close_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        tool_output_code_mode_result(self, "close_agent")
    }
}

#[derive(Debug, Deserialize)]
struct CloseAgentArgs {
    target: String,
    w: Option<ResponseObservationPolicy>,
    #[serde(default)]
    detach: bool,
}

fn status_for_close_output(
    status: &AgentStatus,
    response_delivery: CloseAgentResponseDisposition,
) -> AgentStatus {
    match (status, response_delivery) {
        (
            AgentStatus::Completed(Some(_)),
            CloseAgentResponseDisposition::Suppressed
            | CloseAgentResponseDisposition::AlreadyVisible
            | CloseAgentResponseDisposition::DeliveryPending
            | CloseAgentResponseDisposition::Delivered
            | CloseAgentResponseDisposition::Queued
            | CloseAgentResponseDisposition::PresentationOnly,
        ) => AgentStatus::Completed(None),
        (
            AgentStatus::PendingInit
            | AgentStatus::Running
            | AgentStatus::Interrupted
            | AgentStatus::Completed(_)
            | AgentStatus::Errored(_)
            | AgentStatus::Shutdown
            | AgentStatus::NotFound,
            CloseAgentResponseDisposition::NotApplicable,
        )
        | (
            AgentStatus::PendingInit
            | AgentStatus::Running
            | AgentStatus::Interrupted
            | AgentStatus::Completed(None)
            | AgentStatus::Errored(_)
            | AgentStatus::Shutdown
            | AgentStatus::NotFound,
            CloseAgentResponseDisposition::Suppressed
            | CloseAgentResponseDisposition::AlreadyVisible
            | CloseAgentResponseDisposition::DeliveryPending
            | CloseAgentResponseDisposition::Delivered
            | CloseAgentResponseDisposition::Queued
            | CloseAgentResponseDisposition::PresentationOnly,
        ) => status.clone(),
    }
}

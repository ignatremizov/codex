use super::*;
use crate::CodexThread;
use crate::agent::agent_resolver::resolve_resumable_v1_agent_target;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::control::AgentAdoptionRequest;
use crate::agent::control::AgentResumeOwnership;
use crate::agent::next_thread_spawn_depth;
use crate::agent::response_observation::FinalResponseObservation;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_spec::create_resume_agent_tool;
use codex_protocol::AgentTaskPathMapping;
use codex_protocol::CollabAgentLifecycle;
use codex_protocol::CollabAgentLifecycleAction;
use codex_protocol::protocol::SessionSource;
use codex_tools::ToolSpec;
use std::sync::Arc;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, "resume_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_resume_agent_tool()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        multi_agent_tool_search_info(
            "resume_agent resume reopen closed agent subagent thread id target",
            self.spec(),
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { handle_resume_agent(invocation).await.map(boxed_tool_output) })
    }
}

async fn handle_resume_agent(
    invocation: ToolInvocation,
) -> Result<ResumeAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        turn,
        payload,
        call_id,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: ResumeAgentArgs = parse_arguments(&arguments)?;
    let receiver_thread_id = resolve_resumable_v1_agent_target(&session, &args.id).await?;
    if receiver_thread_id == session.thread_id {
        return Err(FunctionCallError::RespondToModel(
            "an agent cannot resume itself; continue the current turn directly".to_string(),
        ));
    }
    let local_agent_control = session
        .services
        .local_agent_runtime
        .control(session.session_id());
    let receiver_agent = local_agent_control
        .get_agent_presentation_ref(receiver_thread_id)
        .await
        .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
    let resume_plan = local_agent_control
        .plan_agent_resume(receiver_thread_id)
        .await
        .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
    let lifecycle = resume_plan
        .ownership
        .transfers_ownership()
        .then_some(CollabAgentLifecycle {
            action: CollabAgentLifecycleAction::Reattach,
            root_thread_id: ThreadId::from(session.session_id()),
        });
    if args.task.is_some() && resume_plan.ownership == AgentResumeOwnership::CurrentRoot {
        return Err(FunctionCallError::RespondToModel(
            "task can only be assigned during cross-root adoption; resume this agent without task"
                .to_string(),
        ));
    }
    let child_depth = next_thread_spawn_depth(&turn.session_source);
    if resume_plan.ownership.transfers_ownership()
        && exceeds_thread_spawn_depth_limit(child_depth, turn.config.agent_max_depth)
    {
        return Err(FunctionCallError::RespondToModel(
            "Agent depth limit reached. Solve the task yourself.".to_string(),
        ));
    }
    let task_name = resume_plan
        .ownership
        .transfers_ownership()
        .then(|| format!("model_adopt_{}", uuid::Uuid::now_v7().as_simple()));
    let resumed_session_source = thread_spawn_source(
        session.thread_id(),
        &turn.session_source,
        child_depth,
        /*agent_role*/ None,
        task_name,
    )?;
    let live_thread = local_agent_control
        .owned_live_thread(receiver_thread_id)
        .await
        .ok();
    let mut status = match &live_thread {
        Some(thread) => thread.agent_status().await,
        None => AgentStatus::NotFound,
    };
    let needs_restore =
        matches!(status, AgentStatus::NotFound) || resume_plan.ownership.transfers_ownership();
    let mut live_adoption_error = None;
    if let Some(thread) = live_thread
        && !needs_restore
        && receiver_thread_id != session.thread_id()
    {
        match local_agent_control
            .ensure_v1_completion_watcher(
                thread,
                resumed_session_source.clone(),
                args.w,
                status.clone(),
            )
            .await
        {
            Ok(adopted_status) => status = adopted_status,
            Err(err) => {
                live_adoption_error = Some(collab_agent_error(receiver_thread_id, err));
            }
        }
    }

    session
        .emit_turn_item_started(
            &turn,
            &TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                lifecycle: lifecycle.clone(),
                id: call_id.to_string(),
                tool: CollabAgentTool::ResumeAgent,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: Some(args.w.commentary()),
                wake_on_completion: args.w.wake_on_completion_item_value(),
                target_messages: Some(false),
                queue_input: Some(args.w.queue_input()),
                input_batch: None,
                mailbox_input: None,
                deadline_at_ms: None,
                sender_thread_id: session.thread_id,
                receiver_thread_ids: vec![receiver_thread_id],
                receiver_agents: vec![receiver_agent.clone()],
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: Default::default(),
                completion_presentation_agent_ids: None,
            }),
        )
        .await;

    let mut adoption = None;
    let (receiver_agent, error) = if needs_restore {
        let result = Box::pin(try_resume_closed_agent(
            &session,
            &turn,
            receiver_thread_id,
            resumed_session_source.clone(),
            resume_plan.ownership,
            args.id,
            args.task,
        ))
        .await;
        match result {
            Ok((agent, thread, committed_adoption)) => {
                adoption = committed_adoption;
                status = agent.status;
                let error = if !matches!(status, AgentStatus::NotFound)
                    && receiver_thread_id != session.thread_id()
                {
                    match local_agent_control
                        .ensure_v1_completion_watcher(
                            thread,
                            resumed_session_source,
                            args.w,
                            status.clone(),
                        )
                        .await
                    {
                        Ok(adopted_status) => {
                            status = adopted_status;
                            None
                        }
                        Err(err) => Some(collab_agent_error(receiver_thread_id, err)),
                    }
                } else {
                    None
                };
                (
                    local_agent_control
                        .get_agent_presentation_ref(receiver_thread_id)
                        .await
                        .unwrap_or(receiver_agent),
                    error,
                )
            }
            Err(error) => {
                status = AgentStatus::NotFound;
                (receiver_agent, Some(error))
            }
        }
    } else {
        (receiver_agent, live_adoption_error)
    };
    session
        .emit_turn_item_completed(
            &turn,
            TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                lifecycle,
                id: call_id.into(),
                tool: CollabAgentTool::ResumeAgent,
                status: if error.is_some() {
                    CollabAgentToolCallStatus::Failed
                } else {
                    collab_tool_call_status(&status, Some(receiver_thread_id))
                },
                observe_commentary: Some(args.w.commentary()),
                wake_on_completion: args.w.wake_on_completion_item_value(),
                target_messages: Some(false),
                queue_input: Some(args.w.queue_input()),
                input_batch: None,
                mailbox_input: None,
                deadline_at_ms: None,
                sender_thread_id: session.thread_id(),
                receiver_thread_ids: vec![receiver_thread_id],
                receiver_agents: vec![receiver_agent.clone()],
                prompt: None,
                model: None,
                reasoning_effort: None,
                // This lifecycle item describes readiness, not a second final-response delivery.
                // Keep the true status below for runtime handling and the tool result.
                agents_states: [(
                    receiver_thread_id,
                    match &status {
                        AgentStatus::Completed(_) => AgentStatus::Completed(None),
                        AgentStatus::PendingInit
                        | AgentStatus::Running
                        | AgentStatus::Interrupted
                        | AgentStatus::Errored(_)
                        | AgentStatus::Shutdown
                        | AgentStatus::NotFound => status.clone(),
                    },
                )]
                .into_iter()
                .collect(),
                completion_presentation_agent_ids: None,
            }),
        )
        .await;

    if let Some(err) = error {
        return Err(err);
    }
    turn.session_telemetry
        .counter("codex.multi_agent.resume", /*inc*/ 1, &[]);

    let alias = local_agent_control
        .current_agent_alias(receiver_thread_id)
        .await
        .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
    Ok(ResumeAgentResult {
        status,
        adoption,
        agent_id: receiver_thread_id,
        agent_ref: alias.map(|alias| alias.agent_ref.to_string()),
        nickname: receiver_agent.agent_nickname,
        task_path: receiver_agent.task_path,
    })
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
struct ResumeAgentArgs {
    id: String,
    task: Option<String>,
    #[serde(default)]
    w: ResponseObservationPolicy,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ResumeAgentResult {
    pub(crate) status: AgentStatus,
    pub(crate) agent_id: ThreadId,
    pub(crate) agent_ref: Option<String>,
    pub(crate) nickname: Option<String>,
    pub(crate) task_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) adoption: Option<ResumeAgentAdoptionResult>,
}

#[derive(Serialize)]
struct ResumeAgentModelResult<'a> {
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    agent_ref: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_id: Option<ThreadId>,
    nickname: Option<&'a str>,
    task_path: Option<&'a str>,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    adoption: Option<&'a ResumeAgentAdoptionResult>,
}

impl ResumeAgentResult {
    fn model_result(&self) -> ResumeAgentModelResult<'_> {
        let (status, error) = match &self.status {
            // Resume has finished runtime initialization. A thread with no admitted turn still
            // carries PendingInit internally, but is ready to accept input.
            AgentStatus::PendingInit | AgentStatus::Completed(_) => ("idle", None),
            AgentStatus::Running => ("running", None),
            AgentStatus::Interrupted => ("interrupted", None),
            AgentStatus::Errored(error) => ("errored", Some(error.as_str())),
            AgentStatus::Shutdown => ("closed", None),
            AgentStatus::NotFound => ("notFound", None),
        };
        ResumeAgentModelResult {
            agent_ref: self.agent_ref.as_deref(),
            agent_id: self.agent_ref.is_none().then_some(self.agent_id),
            nickname: self.nickname.as_deref(),
            task_path: self.task_path.as_deref(),
            status,
            error,
            adoption: self.adoption.as_ref(),
        }
    }
}

#[cfg(test)]
#[path = "resume_agent_tests.rs"]
mod tests;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ResumeAgentAdoptionResult {
    pub(crate) task_path: Option<String>,
    pub(crate) task_path_mapping: Vec<AgentTaskPathMapping>,
}

impl ToolOutput for ResumeAgentResult {
    fn log_output(&self) -> String {
        tool_output_json_text(self, "resume_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(
            call_id,
            payload,
            &self.model_result(),
            Some(true),
            "resume_agent",
        )
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        tool_output_code_mode_result(&self.model_result(), "resume_agent")
    }
}

async fn try_resume_closed_agent(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    receiver_thread_id: ThreadId,
    session_source: SessionSource,
    ownership: AgentResumeOwnership,
    authored_selector: String,
    task: Option<String>,
) -> Result<
    (
        crate::agent::types::LiveAgent,
        Arc<CodexThread>,
        Option<ResumeAgentAdoptionResult>,
    ),
    FunctionCallError,
> {
    let config =
        build_agent_resume_config(turn.as_ref()).map_err(FunctionCallError::RespondToModel)?;
    let control = session
        .services
        .local_agent_runtime
        .control(session.session_id());
    let result = match ownership {
        AgentResumeOwnership::CurrentRoot => control
            .resume_agent(config, receiver_thread_id, session_source)
            .await
            .map(|(agent, thread)| (agent, thread, None)),
        AgentResumeOwnership::Transfer {
            previous_session_id,
        } => {
            match control
                .resume_agent_from_rollout_adopting(
                    config,
                    receiver_thread_id,
                    session_source,
                    // The handler's post-resume adoption pass applies the requested policy once,
                    // including for standalone rollouts whose persisted source has no parent.
                    ResponseObservationPolicy::from_parts(
                        /*commentary*/ false,
                        FinalResponseObservation::None,
                    ),
                    AgentAdoptionRequest {
                        previous_session_id,
                        authored_selector,
                        task,
                    },
                )
                .await
            {
                Ok((thread, outcome)) => Ok((
                    crate::agent::types::LiveAgent {
                        thread_id: receiver_thread_id,
                        metadata: control
                            .get_agent_metadata(receiver_thread_id)
                            .unwrap_or_default(),
                        status: thread.agent_status().await,
                    },
                    thread,
                    Some(ResumeAgentAdoptionResult {
                        task_path: outcome.task_path,
                        task_path_mapping: outcome
                            .task_path_mapping
                            .into_iter()
                            .map(|mapping| AgentTaskPathMapping {
                                thread_id: mapping.thread_id,
                                previous_task_path: mapping.previous_task_path,
                                task_path: mapping.task_path,
                            })
                            .collect(),
                    }),
                )),
                Err(error) => Err(error),
            }
        }
    };
    result.map_err(|err| collab_agent_error(receiver_thread_id, err))
}

use super::*;
use crate::agent::api::AgentInput;
use crate::agent::api::SpawnRequest;
use crate::agent::child_config::SpawnConfigOptions;
use crate::agent::child_config::SpawnConfigOrigin;
use crate::agent::child_config::SpawnConfigVersion;
use crate::agent::child_config::prepare_agent_spawn_config;
use crate::agent::control::AgentModelInputOrigin;
use crate::agent::control::render_input_preview;
use crate::agent::exceeds_thread_spawn_depth_limit;
use crate::agent::helper_daybreak::turn::explicit_program_for_spawn;
use crate::agent::next_thread_spawn_depth;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::agent::role::DEFAULT_ROLE_NAME;
use crate::agent::types::SpawnAgentForkMode;
use crate::agent::types::SpawnAgentOptions;
use crate::agent::types::SpawnProgramSource;
use crate::tools::handlers::multi_agents_spec::SpawnAgentToolOptions;
use crate::tools::handlers::multi_agents_spec::create_spawn_agent_tool_v1;
use crate::tools::hook_names::HookToolName;
use codex_protocol::protocol::MultiAgentVersion;
use codex_tools::ToolSpec;

#[derive(Default)]
pub(crate) struct Handler {
    options: SpawnAgentToolOptions,
}

impl Handler {
    pub(crate) fn new(options: SpawnAgentToolOptions) -> Self {
        Self { options }
    }
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, "spawn_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_spawn_agent_tool_v1(self.options.clone())
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        multi_agent_tool_search_info(
            "spawn_agent spawn agent subagent sub-agent delegate delegation parallel work worker explorer no-apps fork model reasoning",
            self.spec(),
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { handle_spawn_agent(invocation).await.map(boxed_tool_output) })
    }
}

async fn handle_spawn_agent(
    invocation: ToolInvocation,
) -> Result<SpawnAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let turn = &step_context.turn;
    let arguments = function_arguments(payload)?;
    let args: SpawnAgentArgs = parse_arguments(&arguments)?;
    let role_name = args
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty());
    let input_items = parse_collab_input(args.message, args.items)?;
    let session_source = turn.session_source.clone();
    let child_depth = next_thread_spawn_depth(&session_source);
    let max_depth = turn.config.agent_max_depth;
    if exceeds_thread_spawn_depth_limit(child_depth, max_depth) {
        return Err(FunctionCallError::RespondToModel(
            "Agent depth limit reached. Solve the task yourself.".to_string(),
        ));
    }
    let input_items = crate::codex_thread::resolve_client_inputs(input_items)
        .await
        .map_err(collab_spawn_error)?;
    let prompt = render_input_preview(&input_items);
    let fork_mode = args.fork_context.then_some(SpawnAgentForkMode::FullHistory);
    let prepared = prepare_agent_spawn_config(
        &session,
        step_context.as_ref(),
        SpawnConfigOptions {
            origin: SpawnConfigOrigin::Model,
            version: SpawnConfigVersion::V1,
            fork_mode: fork_mode.as_ref(),
            role_name,
            model: args.model.as_deref(),
            reasoning_effort: args.reasoning_effort.clone(),
            service_tier: args.service_tier,
        },
    )
    .await
    .map_err(FunctionCallError::RespondToModel)?;
    session
        .emit_turn_item_started(
            turn,
            &TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                lifecycle: None,
                id: call_id.to_string(),
                tool: CollabAgentTool::SpawnAgent,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: Some(args.w.commentary()),
                wake_on_completion: args.w.wake_on_completion_item_value(),
                target_messages: Some(false),
                queue_input: Some(args.w.queue_input()),
                input_batch: None,
                mailbox_input: None,
                deadline_at_ms: None,
                sender_thread_id: session.thread_id,
                receiver_thread_ids: Vec::new(),
                receiver_agents: Vec::new(),
                prompt: Some(prompt.clone()),
                model: Some(args.model.clone().unwrap_or_default()),
                reasoning_effort: Some(args.reasoning_effort.clone().unwrap_or_default()),
                agents_states: Default::default(),
                completion_presentation_agent_ids: None,
            }),
        )
        .await;
    let config = prepared.config;
    let source = thread_spawn_source(
        session.thread_id,
        &turn.session_source,
        child_depth,
        prepared.role_name.as_deref(),
        /*task_name*/ None,
    )?;
    let options = SpawnAgentOptions {
        task: args.task,
        service_tier: prepared.service_tier,
        request_country: step_context.settings.request_country().clone(),
        fork_parent_spawn_call_id: fork_mode.as_ref().map(|_| call_id.to_string()),
        fork_mode: fork_mode.clone(),
        parent_thread_id: Some(session.thread_id),
        parent_turn_id: Some(turn.sub_id.clone()),
        root_turn_id: turn.turn_metadata_state.root_turn_id(),
        inherited_client_metadata: turn.turn_metadata_state.client_metadata_for_child(),
        turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
        environments: Some(step_context.inherited_environments.clone()),
        disabled_plugin_ids: Some(turn.disabled_plugin_ids.clone()),
        multi_agent_v2_usage_hints: None,
        response_observation: args.w,
        cyber_access_program: explicit_program_for_spawn(turn),
        cyber_access_program_source: SpawnProgramSource::ParentTurn,
    };
    let result = async {
        match session
            .services
            .local_agent_runtime
            .user_control(session.session_id())
        {
            Ok(control) => {
                control
                    .spawn_model_agent_with_metadata(
                        config,
                        input_items,
                        Some(source),
                        options,
                        AgentModelInputOrigin {
                            sender: session.presentation_id(),
                            sender_turn_id: turn.sub_id.clone(),
                        },
                    )
                    .await
            }
            Err(error)
                if matches!(
                    error.details(),
                    codex_protocol::error::CodexErrorDetails::UnsupportedOperation(_)
                ) =>
            {
                // A selected host owns its operation and attribution contract. Never route
                // its spawn through the accompanying native bookkeeping runtime.
                session
                    .services
                    .agent_control
                    .spawn(SpawnRequest {
                        caller: session.thread_id,
                        config,
                        input: AgentInput::UserInput(input_items),
                        source,
                        options,
                    })
                    .await
            }
            Err(error) => Err(error),
        }
    }
    .await
    .map_err(|err| {
        record_collab_spawn_failure(
            &turn.session_telemetry,
            turn.config.apps_mcp_product_sku.as_deref(),
            &err,
            &call_id,
            &turn.sub_id,
            fork_mode.as_ref(),
            MultiAgentVersion::V1,
        );
        collab_spawn_error(err)
    });
    let (new_thread_id, status) = match &result {
        Ok((spawned_agent, _)) => {
            turn.session_telemetry.record_multi_agent_spawned(
                session.session_id(),
                &turn.sub_id,
                spawned_agent.thread_id,
            );
            (Some(spawned_agent.thread_id), spawned_agent.status.clone())
        }
        Err(_) => (None, AgentStatus::NotFound),
    };
    let (new_agent_ref, task_path) = match new_thread_id {
        Some(thread_id) => match session
            .services
            .local_agent_runtime
            .control(session.session_id())
            .model_visible_agent_identity_for_version(MultiAgentVersion::V1, thread_id)
            .await
        {
            Ok(crate::context::AgentContextIdentity::V1 {
                agent_ref,
                task_path,
                ..
            }) => (agent_ref, task_path),
            Ok(_) => (None, None),
            Err(error) => {
                tracing::warn!(%thread_id, %error, "spawn accepted without an available local alias");
                (None, None)
            }
        },
        None => (None, None),
    };
    let agent_snapshot = result.as_ref().ok().map(|(_, config)| config);
    let new_agent_nickname =
        agent_snapshot.and_then(|snapshot| snapshot.session_source.get_nickname());
    let new_agent_role =
        agent_snapshot.and_then(|snapshot| snapshot.session_source.get_agent_role());
    let effective_model = agent_snapshot
        .map(|snapshot| snapshot.model.clone())
        .unwrap_or_else(|| args.model.clone().unwrap_or_default());
    let effective_reasoning_effort = agent_snapshot
        .and_then(|snapshot| snapshot.reasoning_effort.clone())
        .unwrap_or(args.reasoning_effort.unwrap_or_default());
    let nickname = new_agent_nickname.clone();
    let receiver_thread_ids = new_thread_id.into_iter().collect();
    let receiver_agents = new_thread_id
        .map(|thread_id| CollabAgentRef {
            thread_id,
            agent_ref: new_agent_ref.as_ref().map(ToString::to_string),
            task_path: task_path.clone(),
            agent_nickname: new_agent_nickname,
            agent_role: new_agent_role,
        })
        .into_iter()
        .collect();
    let agents_states = new_thread_id
        .map(|thread_id| [(thread_id, status.clone())].into_iter().collect())
        .unwrap_or_default();
    session
        .emit_turn_item_completed(
            turn,
            TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                lifecycle: None,
                id: call_id.into(),
                tool: CollabAgentTool::SpawnAgent,
                status: collab_tool_call_status(&status, new_thread_id),
                observe_commentary: Some(args.w.commentary()),
                wake_on_completion: args.w.wake_on_completion_item_value(),
                target_messages: Some(false),
                queue_input: Some(args.w.queue_input()),
                input_batch: None,
                mailbox_input: None,
                deadline_at_ms: None,
                sender_thread_id: session.thread_id,
                receiver_thread_ids,
                receiver_agents,
                prompt: Some(prompt),
                model: Some(effective_model),
                reasoning_effort: Some(effective_reasoning_effort),
                agents_states,
                completion_presentation_agent_ids: None,
            }),
        )
        .await;
    let (spawned_agent, _) = result?;
    let role_tag = role_name.unwrap_or(DEFAULT_ROLE_NAME);
    turn.session_telemetry.counter(
        "codex.multi_agent.spawn",
        /*inc*/ 1,
        &[("role", role_tag), ("version", "v1")],
    );

    Ok(SpawnAgentResult {
        agent_id: spawned_agent.thread_id.to_string(),
        nickname,
        agent_ref: new_agent_ref.map(|agent_ref| agent_ref.to_string()),
        task_path,
    })
}

impl CoreToolRuntime for Handler {
    fn function_hook_tool_name(&self, _invocation: &ToolInvocation) -> HookToolName {
        HookToolName::spawn_agent()
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
struct SpawnAgentArgs {
    task: Option<String>,
    message: Option<String>,
    items: Option<Vec<UserInput>>,
    agent_type: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    service_tier: Option<String>,
    #[serde(default)]
    fork_context: bool,
    #[serde(default)]
    w: ResponseObservationPolicy,
}

#[derive(Debug, Serialize)]
pub(crate) struct SpawnAgentResult {
    agent_id: String,
    nickname: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    agent_ref: Option<String>,
    task_path: Option<String>,
}

impl ToolOutput for SpawnAgentResult {
    fn log_output(&self) -> String {
        tool_output_json_text(self, "spawn_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), "spawn_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        tool_output_code_mode_result(self, "spawn_agent")
    }
}

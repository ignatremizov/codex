use super::*;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::ThreadStoreBuilder;
use crate::agent::child_config::apply_spawn_agent_service_tier;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::child_config::build_agent_spawn_config;
use crate::agent::response_observation::FinalResponseObservation;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::agent::types::SpawnAgentOptions;
use crate::config::AgentRoleConfig;
use crate::config::Config;
use crate::config::DEFAULT_AGENT_MAX_DEPTH;
use crate::config::MultiAgentMessageDelivery;
use crate::config::PermissionProfileSnapshot;
use crate::context::AgentContextIdentity;
use crate::context::SubagentNotification;
use crate::environment_selection::EnvironmentAttachment;
use crate::environment_selection::EnvironmentConfigOrigin;
use crate::environment_selection::TurnEnvironmentState;
use crate::function_tool::FunctionCallError;
use crate::init_state_db;
use crate::local_agent_graph_store_from_state_db;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_auth_config_home_and_rx;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::tests::update_selected_settings_for_test;
use crate::session::tests::update_turn_settings_for_test;
use crate::session::turn_context::TurnContext;
use crate::session_prefix::format_inter_agent_completion_message;
use crate::session_prefix::format_subagent_notification_message;
use crate::thread_manager::CapturedAgentOperation;
use crate::tools::context::ToolOutput;
use crate::tools::handlers::multi_agents_v2::FollowupTaskHandler as FollowupTaskHandlerV2;
use crate::tools::handlers::multi_agents_v2::InterruptAgentHandler;
use crate::tools::handlers::multi_agents_v2::ListAgentsHandler as ListAgentsHandlerV2;
use crate::tools::handlers::multi_agents_v2::SendMessageHandler as SendMessageHandlerV2;
use crate::tools::handlers::multi_agents_v2::SpawnAgentHandler as SpawnAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::WaitAgentHandler as WaitAgentHandlerV2;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_context_fragments::ContextualUserFragment;
use codex_extension_api::empty_extension_registry;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::RolloutItem;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider_info::built_in_model_providers;
use codex_models_manager::manager::ModelCatalogSettings;
use codex_models_manager::manager::StaticModelsManager;
use codex_otel::MULTI_AGENT_SPAWN_FAILURE_METRIC;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileSystemAccessMode;
use codex_protocol::protocol::FileSystemPath;
use codex_protocol::protocol::FileSystemSandboxEntry;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentCompletionModelVisibility;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::protocol::is_sub_agent_completion_context_response_item_id;
use codex_protocol::protocol::sub_agent_completion_model_visibility_from_response_item_id;
use codex_protocol::turn_input::TurnStartOptions;
use codex_protocol::user_input::UserInput;
use codex_state::DirectionalThreadSpawnEdgeStatus;
use codex_thread_store::LoadSubAgentCompletionContextItemParams;
use codex_thread_store::PersistContext;
use codex_user_input::ResolvedUserInput;
use core_test_support::TempDirExt;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

fn set_agent_control(
    session: &mut crate::session::session::Session,
    control: crate::agent::LocalAgentControl,
) {
    session.services.local_agent_runtime = control.runtime.clone();
    session.services.agent_control = Arc::new(control);
}
#[path = "multi_agents/send_input_batch_handler_tests.rs"]
mod send_input_batch;

fn bind_session_to_thread(session: &mut Session, thread: &crate::CodexThread) {
    session.services.local_agent_runtime = thread.session.services.local_agent_runtime.clone();
    session.services.agent_control = Arc::clone(&thread.session.services.agent_control);
    session.thread_id = thread.session.thread_id;
}

fn invocation(
    session: Arc<crate::session::session::Session>,
    turn: Arc<TurnContext>,
    tool_name: &str,
    payload: ToolPayload,
) -> ToolInvocation {
    let step_context = StepContext::for_test(Arc::clone(&turn));
    ToolInvocation {
        session,
        step_context,
        turn,
        cancellation_token: CancellationToken::new(),
        tracker: Arc::new(Mutex::new(TurnDiffTracker::default())),
        call_id: "call-1".into(),
        tool_name: codex_tools::ToolName::plain(tool_name),
        source: crate::tools::context::ToolCallSource::Direct,
        payload,
        native_call: None,
        environments: Default::default(),
    }
}

fn function_payload(args: serde_json::Value) -> ToolPayload {
    ToolPayload::Function {
        arguments: args.to_string(),
    }
}

fn parse_agent_id(id: &str) -> ThreadId {
    ThreadId::from_string(id).expect("agent id should be valid")
}

async fn wait_for_recorded_agent_input(
    thread: &crate::CodexThread,
    sender: ThreadId,
    expected: &[UserInput],
) {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = thread
                .next_event()
                .await
                .expect("event stream should stay open");
            if let EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::AgentMessage(item),
                ..
            }) = event.msg
            {
                let Some(attribution) = item.attribution else {
                    continue;
                };
                assert_eq!(
                    (
                        attribution.sender.thread_id,
                        attribution.recipient.thread_id,
                        item.input.as_deref(),
                    ),
                    (sender, thread.session.thread_id(), Some(expected)),
                );
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for recorded attributed agent input");
}

fn thread_manager() -> ThreadManager {
    ThreadManager::with_models_provider_for_tests(
        CodexAuth::from_api_key("dummy"),
        built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone(),
    )
}

async fn spawn_idle_v1_child(parent: &Arc<crate::CodexThread>, config: Config) -> ThreadId {
    let parent_thread_id = parent.session.thread_id();
    parent
        .session
        .services
        .local_agent_runtime
        .control(parent.session.session_id())
        .spawn_idle_agent_with_metadata(
            config,
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: Some("Test Child".to_string()),
                agent_role: None,
            })),
            SpawnAgentOptions {
                parent_thread_id: Some(parent_thread_id),
                response_observation: ResponseObservationPolicy::from_parts(
                    /*commentary*/ false,
                    FinalResponseObservation::None,
                ),
                ..Default::default()
            },
        )
        .await
        .expect("idle V1 child should spawn")
        .target_thread_id
}

async fn wait_for_agent_status(thread: &crate::CodexThread, expected: &AgentStatus) {
    timeout(Duration::from_secs(5), async {
        loop {
            if &thread.agent_status().await == expected {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("agent status publication");
}

async fn wait_for_agent_turn_started(thread: &crate::CodexThread) {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = thread.next_event().await.expect("child event");
            if matches!(event.msg, EventMsg::TurnStarted(_)) {
                break;
            }
        }
    })
    .await
    .expect("child turn start");
}

async fn subagent_notification_texts(session: &crate::session::session::Session) -> Vec<String> {
    session
        .clone_history()
        .await
        .raw_items()
        .filter_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "user" => {
                content.iter().find_map(|content| match content {
                    ContentItem::InputText { text } | ContentItem::OutputText { text, .. }
                        if SubagentNotification::matches_text(text) =>
                    {
                        Some(text.clone())
                    }
                    ContentItem::InputText { .. }
                    | ContentItem::OutputText { .. }
                    | ContentItem::InputImage { .. }
                    | ContentItem::InputAudio { .. } => None,
                })
            }
            ResponseItem::AgentMessage { content, .. } => {
                content.iter().find_map(|content| match content {
                    AgentMessageInputContent::InputText { text }
                        if SubagentNotification::matches_text(text) =>
                    {
                        Some(text.clone())
                    }
                    AgentMessageInputContent::InputText { .. }
                    | AgentMessageInputContent::EncryptedContent { .. } => None,
                })
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::Message { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => None,
        })
        .collect()
}

async fn publish_agent_turn_started(
    thread: &crate::CodexThread,
    turn: &crate::session::turn_context::TurnContext,
) {
    timeout(
        Duration::from_secs(5),
        thread.session.send_event(
            turn,
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: Some(turn.attribution()),
                turn_id: turn.sub_id.clone(),
                client_turn_id: None,
                root_turn_id: turn.turn_metadata_state.root_turn_id(),
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
                agent_queue: None,
            }),
        ),
    )
    .await
    .expect("child turn start delivery");
}

async fn wait_for_parent_completion_messages(
    parent: &crate::CodexThread,
    worker_path: &AgentPath,
    expected: &[String],
) {
    let ids = timeout(Duration::from_secs(5), async {
        loop {
            let ids = parent
                .session
                .input_queue
                .pending_mailbox_response_item_ids(/*turn_state*/ None)
                .await;
            if ids.len() >= expected.len() {
                break ids;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("parent completion notification");
    assert_eq!(ids.len(), expected.len());
    for (id, message) in ids.into_iter().zip(expected) {
        assert!(is_sub_agent_completion_context_response_item_id(&id));
        let mut communication = InterAgentCommunication::new(
            worker_path.clone(),
            AgentPath::root(),
            Vec::new(),
            message.clone(),
            /*trigger_turn*/ false,
        );
        communication.id = Some(id.clone());
        let stored = parent
            .session
            .services
            .thread_store
            .load_sub_agent_completion_context_item(LoadSubAgentCompletionContextItemParams {
                thread_id: parent.session.thread_id(),
                include_archived: false,
                response_item_id: id,
            })
            .await
            .expect("canonical completion exists before mailbox admission");
        assert_eq!(stored, Some(communication.to_model_input_item()));
    }
    assert!(
        !parent
            .session
            .input_queue
            .has_trigger_turn_mailbox_items()
            .await
    );
}

async fn install_role_with_model_override(turn: &mut TurnContext) -> String {
    let role_name = "fork-context-role".to_string();
    tokio::fs::create_dir_all(&turn.config.codex_home)
        .await
        .expect("codex home should be created");
    let role_config_path = turn
        .config
        .codex_home
        .as_path()
        .join("fork-context-role.toml");
    tokio::fs::write(
        &role_config_path,
        r#"model = "gpt-5-role-override"
model_reasoning_effort = "minimal"

[agents]
allow_history_forks = true
"#,
    )
    .await
    .expect("role config should be written");

    let mut config = (*turn.config).clone();
    config.agent_roles.insert(
        role_name.clone(),
        AgentRoleConfig {
            description: Some("Role with model overrides".to_string()),
            config_file: Some(role_config_path),
            nickname_candidates: None,
        },
    );
    turn.config = Arc::new(config);

    role_name
}

fn set_turn_config(turn: &mut TurnContext, config: crate::config::Config) {
    turn.multi_agent_version = config.multi_agent_version_from_features();
    turn.config = Arc::new(config);
}

fn expect_text_output<T>(output: T) -> (String, Option<bool>)
where
    T: ToolOutput,
{
    let response = output.to_response_item(
        "call-1",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );
    match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => {
            let content = match output.body {
                FunctionCallOutputBody::Text(text) => text,
                FunctionCallOutputBody::ContentItems(items) => {
                    codex_protocol::models::function_call_output_content_items_to_text(&items)
                        .unwrap_or_default()
                }
            };
            (content, output.success)
        }
        other => panic!("expected function output, got {other:?}"),
    }
}

#[derive(Debug, Deserialize)]
struct ListAgentsResult {
    agents: Vec<ListedAgentResult>,
}

#[derive(Debug, Deserialize)]
struct ListedAgentResult {
    agent_name: String,
    agent_status: serde_json::Value,
    last_task_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InterruptAgentResult {
    previous_status: AgentStatus,
}

#[tokio::test]
async fn handler_rejects_non_function_payloads() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        ToolPayload::Custom {
            input: "hello".to_string(),
        },
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("payload should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "collab handler received unsupported payload".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_rejects_empty_message() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "   "})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("empty message should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("Empty message can't be sent to an agent".to_string())
    );
}

#[tokio::test]
async fn spawn_agent_rejects_when_message_and_items_are_both_set() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "hello",
            "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
        })),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("message+items should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Provide either message or items, but not both".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_limit_failure_emits_bounded_metric() {
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-core",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .expect("create in-memory metrics client");
    let (_session, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config.agent_max_threads = Some(0);
    config.apps_mcp_product_sku = Some("codex".to_string());
    let manager = thread_manager();
    let parent = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start the metric fixture's owning parent");
    let mut turn = parent.thread.session.new_default_turn().await;
    let context = Arc::get_mut(&mut turn).expect("new unshared turn");
    context.session_telemetry = context
        .session_telemetry
        .clone()
        .with_metrics(metrics.clone());

    let Err(err) = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::clone(&parent.thread.session),
            turn,
            "spawn_agent",
            function_payload(json!({"message": "inspect this repo"})),
        ))
        .await
    else {
        panic!("spawn_agent should respect the thread limit");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "collab spawn failed: agent thread limit reached".to_string()
        )
    );

    let snapshot = metrics.snapshot().expect("snapshot spawn metrics");
    let failure_metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == MULTI_AGENT_SPAWN_FAILURE_METRIC)
        .expect("spawn failure metric");
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = failure_metric.data() else {
        panic!("expected spawn failure counter");
    };
    let points = sum.data_points().collect::<Vec<_>>();
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].value(), 1);
    assert_eq!(
        points[0]
            .attributes()
            .map(|attribute| (
                attribute.key.as_str().to_string(),
                attribute.value.as_str().to_string(),
            ))
            .collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            ("detail".to_string(), "registry_capacity".to_string()),
            ("error_kind".to_string(), "agent_limit_reached".to_string()),
            ("fork_mode".to_string(), "none".to_string()),
            ("multi_agent_version".to_string(), "v1".to_string()),
            ("product_sku".to_string(), "codex".to_string()),
            ("reason".to_string(), "limit_reached".to_string()),
        ])
    );
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("stop the metric fixture's parent");
}

#[tokio::test]
async fn spawn_agent_uses_explorer_role_and_preserves_approval_policy() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    let provider_info =
        built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["ollama"].clone();
    config.model_provider_id = "ollama".to_string();
    config.model_provider = provider_info.clone();
    config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy should be set");
    let root = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("root thread should start");
    let session = Arc::clone(&root.thread.session);
    let turn = root.thread.session.new_default_turn().await;

    let mut invocation = invocation(
        session,
        turn,
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "agent_type": "explorer"
        })),
    );
    let settings = Arc::make_mut(
        &mut Arc::get_mut(&mut invocation.step_context)
            .expect("unshared invocation step")
            .settings,
    );
    update_selected_settings_for_test(settings, |selected| {
        selected.request_country = codex_protocol::RequestCountry::UNKNOWN;
    });
    let output = SpawnAgentHandler::default()
        .handle(invocation)
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let agent_id = parse_agent_id(&result.agent_id);
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );
    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(
        snapshot.request_country,
        codex_protocol::RequestCountry::UNKNOWN
    );
    assert_eq!(snapshot.approval_policy, AskForApproval::OnRequest);
    assert_eq!(snapshot.model_provider_id, "ollama");
}

#[tokio::test]
async fn spawn_agent_rejects_history_fork_without_user_authorization() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let err = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "fork_context": true
            })),
        ))
        .await
        .err()
        .expect("history fork should require user authorization");

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Parent-history forks are disabled by user configuration. Spawn without inherited \
             history, or ask the user to set `agents.allow_history_forks = true` globally or in \
             the selected agent role config."
                .to_string(),
        )
    );
}

#[tokio::test]
async fn spawn_agent_history_fork_applies_authorized_role_override() {
    #[derive(Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let expected_provider = turn.config.model_provider_id.clone();
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    session.instance_id = root.thread.session.instance_id;
    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "agent_type": role_name,
                "fork_context": true
            })),
        ))
        .await
        .expect("role-authorized history fork should apply agent_type");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let snapshot = manager
        .get_thread(parse_agent_id(&result.agent_id))
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(snapshot.model, "gpt-5-role-override");
    assert_eq!(snapshot.reasoning_effort, Some(ReasoningEffort::Minimal));
    assert_eq!(snapshot.model_provider_id, expected_provider);
}

#[tokio::test]
async fn spawn_agent_explicit_model_overrides_configured_role_model_and_effort_defaults() {
    #[derive(Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    session.instance_id = root.thread.session.instance_id;

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    for (message, requested_effort, expected_effort) in [
        ("inspect the API", Some("high"), Some(ReasoningEffort::High)),
        (
            "inspect the TUI",
            /*requested_effort*/ None,
            Some(ReasoningEffort::Medium),
        ),
    ] {
        let arguments = if let Some(requested_effort) = requested_effort {
            json!({
                "message": message,
                "agent_type": role_name.clone(),
                "model": "gpt-5.5",
                "reasoning_effort": requested_effort,
            })
        } else {
            json!({
                "message": message,
                "agent_type": role_name.clone(),
                "model": "gpt-5.5",
            })
        };
        let output = SpawnAgentHandler::default()
            .handle(invocation(
                session.clone(),
                turn.clone(),
                "spawn_agent",
                function_payload(arguments),
            ))
            .await
            .expect("explicit model settings should override configured role defaults");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(
            (snapshot.model, snapshot.reasoning_effort),
            ("gpt-5.5".to_string(), expected_effort)
        );
    }
}

#[tokio::test]
async fn multi_agent_v2_spawn_fork_turns_all_applies_agent_type_override() {
    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "fork_context_v2",
                "agent_type": role_name,
                "fork_turns": "all"
            })),
        ))
        .await
        .expect("fork_turns=all should apply agent_type overrides");
}

fn service_tier_test_catalog() -> codex_protocol::openai_models::ModelsResponse {
    let mut catalog = codex_models_manager::bundled_models_response().expect("bundled models");
    let mut model = catalog
        .models
        .iter()
        .find(|model| model.slug == "gpt-5.5")
        .expect("current model")
        .clone();
    model.slug = "test-model-without-fast".to_string();
    model.service_tiers.clear();
    model.additional_speed_tiers.clear();
    model.default_service_tier = None;
    catalog.models.push(model);
    catalog
}

#[tokio::test]
async fn spawn_agent_service_tier_uses_configured_preference_for_the_child_model() {
    let (_session, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config.model = Some("test-model-without-fast".to_string());
    config.model_catalog = Some(service_tier_test_catalog());
    config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    assert_eq!(root.thread.config_snapshot().await.service_tier, None);

    config.model = Some("gpt-5.5".to_string());
    apply_spawn_agent_service_tier(
        root.thread.session.as_ref(),
        &mut config,
        /*parent_service_tier*/ None,
        /*requested_service_tier*/ None,
    )
    .await
    .expect("root preference should be resolved against the child model");

    assert_eq!(
        config.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[tokio::test]
async fn spawn_agent_service_tier_override_validates_the_effective_child_model() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    {
        let (mut session, mut turn) = make_session_and_context().await;
        Arc::make_mut(&mut turn.config)
            .multi_agent_v2
            .expose_spawn_agent_service_tier = true;
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(
            &mut session,
            root.thread
                .session
                .services
                .local_agent_runtime
                .control(root.thread.session.session_id()),
        );
        session.thread_id = root.thread_id;
        session.instance_id = root.thread.session.instance_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "model": "gpt-5.5",
                    "service_tier": ServiceTier::Fast.request_value()
                })),
            ))
            .await
            .expect("spawn_agent should accept a supported explicit service tier");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(
            snapshot.service_tier,
            Some(ServiceTier::Fast.request_value().to_string())
        );
        assert_eq!(
            snapshot.reasoning_effort,
            Some(ReasoningEffort::Medium),
            "model-only overrides should use the selected model's catalog default"
        );
    }

    {
        let (session, mut turn) = make_session_and_context().await;
        Arc::make_mut(&mut turn.config)
            .multi_agent_v2
            .expose_spawn_agent_service_tier = true;
        let err = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "model": "gpt-5.5",
                    "service_tier": "turbo"
                })),
            ))
            .await
            .err()
            .expect("unknown service tier should be rejected");

        assert_eq!(
            err,
            FunctionCallError::RespondToModel(
                "Service tier `turbo` is unavailable for model `gpt-5.5`. Omit service_tier to inherit the usual tier."
                    .to_string()
            )
        );
    }

    {
        let (mut session, mut turn) = make_session_and_context().await;
        let catalog = service_tier_test_catalog();
        let mut config = (*turn.config).clone();
        config.multi_agent_v2.expose_spawn_agent_service_tier = true;
        config.model_catalog = Some(catalog.clone());
        set_turn_config(&mut turn, config);
        session.services.models_manager = Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            catalog,
            codex_models_manager::ModelOrigin::ExplicitConfig,
        ));
        let err = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "model": "test-model-without-fast",
                    "service_tier": ServiceTier::Fast.request_value()
                })),
            ))
            .await
            .err()
            .expect("tier unsupported by the final child model should be rejected");

        assert_eq!(
            err,
            FunctionCallError::RespondToModel(
                "Service tier `priority` is unavailable for model `test-model-without-fast`. Omit service_tier to inherit the usual tier."
                    .to_string()
            )
        );
    }
}

#[tokio::test]
async fn spawn_agent_service_tier_inheritance_preserves_supported_or_configured_tiers() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    {
        let (mut session, turn) = make_session_and_context().await;
        let mut turn = turn
            .with_model("gpt-5.5".to_string(), &session.services.models_manager)
            .await;
        let mut config = (*turn.config).clone();
        config.model_catalog = Some(service_tier_test_catalog());
        config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
        turn.config = Arc::new(config);
        let service_tier = turn.config.service_tier.clone();
        update_turn_settings_for_test(&mut turn, |settings| {
            update_selected_settings_for_test(settings, |selected| {
                selected.service_tier = service_tier;
            });
        });
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(
            &mut session,
            root.thread
                .session
                .services
                .local_agent_runtime
                .control(root.thread.session.session_id()),
        );
        session.services.models_manager = Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            service_tier_test_catalog(),
            codex_models_manager::ModelOrigin::ExplicitConfig,
        ));
        session.thread_id = root.thread_id;
        session.instance_id = root.thread.session.instance_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "service_tier": "default"
                })),
            ))
            .await
            .expect("spawn_agent should ignore a tier argument by default");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(
            snapshot.service_tier,
            Some(ServiceTier::Fast.request_value().to_string())
        );
    }

    {
        let (mut session, turn) = make_session_and_context().await;
        let mut turn = turn
            .with_model("gpt-5.5".to_string(), &session.services.models_manager)
            .await;
        let mut config = (*turn.config).clone();
        config.model_catalog = Some(service_tier_test_catalog());
        config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
        turn.config = Arc::new(config);
        let service_tier = turn.config.service_tier.clone();
        update_turn_settings_for_test(&mut turn, |settings| {
            update_selected_settings_for_test(settings, |selected| {
                selected.service_tier = service_tier;
            });
        });
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(
            &mut session,
            root.thread
                .session
                .services
                .local_agent_runtime
                .control(root.thread.session.session_id()),
        );
        session.services.models_manager = Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            service_tier_test_catalog(),
            codex_models_manager::ModelOrigin::ExplicitConfig,
        ));
        session.thread_id = root.thread_id;
        session.instance_id = root.thread.session.instance_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "model": "test-model-without-fast"
                })),
            ))
            .await
            .expect("spawn_agent should clear unsupported inherited service tier");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(snapshot.service_tier, None);
    }

    {
        let (mut session, mut turn) = make_session_and_context().await;
        tokio::fs::create_dir_all(&turn.config.codex_home)
            .await
            .expect("codex home should be created");
        let role_config_path = turn
            .config
            .codex_home
            .as_path()
            .join("service-tier-role.toml");
        tokio::fs::write(
            &role_config_path,
            r#"model = "gpt-5.5"
service_tier = "priority"
"#,
        )
        .await
        .expect("role config should be written");

        let role_name = "service-tier-role".to_string();
        let mut config = (*turn.config).clone();
        config.agent_roles.insert(
            role_name.clone(),
            AgentRoleConfig {
                description: Some("Role with a child service tier".to_string()),
                config_file: Some(role_config_path),
                nickname_candidates: None,
            },
        );
        turn.config = Arc::new(config);
        let service_tier = turn.config.service_tier.clone();
        update_turn_settings_for_test(&mut turn, |settings| {
            update_selected_settings_for_test(settings, |selected| {
                selected.service_tier = service_tier;
            });
        });
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(
            &mut session,
            root.thread
                .session
                .services
                .local_agent_runtime
                .control(root.thread.session.session_id()),
        );
        session.thread_id = root.thread_id;
        session.instance_id = root.thread.session.instance_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "agent_type": role_name
                })),
            ))
            .await
            .expect("spawn_agent should preserve the child role service tier");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(
            snapshot.service_tier,
            Some(ServiceTier::Fast.request_value().to_string())
        );
    }
}

#[tokio::test]
async fn spawn_agent_role_service_tier_falls_back_to_supported_parent_tier() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    let (mut session, turn) = make_session_and_context().await;
    let mut turn = turn
        .with_model("gpt-5.5".to_string(), &session.services.models_manager)
        .await;
    tokio::fs::create_dir_all(&turn.config.codex_home)
        .await
        .expect("codex home should be created");
    let role_config_path = turn.config.codex_home.as_path().join("tiered-role.toml");
    tokio::fs::write(
        &role_config_path,
        r#"model = "gpt-5.5"
service_tier = "turbo"
"#,
    )
    .await
    .expect("role config should be written");

    let role_name = "tiered-role".to_string();
    let mut config = (*turn.config).clone();
    config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
    config.agent_roles.insert(
        role_name.clone(),
        AgentRoleConfig {
            description: Some("Role with an unsupported child tier".to_string()),
            config_file: Some(role_config_path),
            nickname_candidates: None,
        },
    );
    turn.config = Arc::new(config);
    let service_tier = turn.config.service_tier.clone();
    update_turn_settings_for_test(&mut turn, |settings| {
        update_selected_settings_for_test(settings, |selected| {
            selected.service_tier = service_tier;
        });
    });
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    session.instance_id = root.thread.session.instance_id;

    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "agent_type": role_name
            })),
        ))
        .await
        .expect("spawn_agent should fall back to the supported parent tier");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let snapshot = manager
        .get_thread(parse_agent_id(&result.agent_id))
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(
        snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[tokio::test]
async fn spawn_agent_role_service_tier_does_not_hide_invalid_spawn_request() {
    let (session, mut turn) = make_session_and_context().await;
    tokio::fs::create_dir_all(&turn.config.codex_home)
        .await
        .expect("codex home should be created");
    let role_config_path = turn.config.codex_home.as_path().join("tiered-role.toml");
    tokio::fs::write(
        &role_config_path,
        r#"model = "gpt-5.5"
service_tier = "priority"
"#,
    )
    .await
    .expect("role config should be written");

    let role_name = "tiered-role".to_string();
    let mut config = (*turn.config).clone();
    config.multi_agent_v2.expose_spawn_agent_service_tier = true;
    config.agent_roles.insert(
        role_name.clone(),
        AgentRoleConfig {
            description: Some("Role with a supported child tier".to_string()),
            config_file: Some(role_config_path),
            nickname_candidates: None,
        },
    );
    turn.config = Arc::new(config);

    let result = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "agent_type": role_name,
                "service_tier": "turbo"
            })),
        ))
        .await;

    assert_eq!(
        result.err(),
        Some(FunctionCallError::RespondToModel(
            "Service tier `turbo` is unavailable for model `gpt-5.5`. Omit service_tier to inherit the usual tier."
                .to_string()
        ))
    );
}

#[tokio::test]
async fn spawn_agent_full_history_fork_accepts_explicit_service_tier() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    let (mut session, turn) = make_session_and_context().await;
    let mut turn = turn
        .with_model("gpt-5.5".to_string(), &session.services.models_manager)
        .await;
    let mut config = (*turn.config).clone();
    config.agent_allow_history_forks = true;
    config.multi_agent_v2.expose_spawn_agent_service_tier = true;
    set_turn_config(&mut turn, config);
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    session.instance_id = root.thread.session.instance_id;

    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "fork_context": true,
                "service_tier": ServiceTier::Fast.request_value()
            })),
        ))
        .await
        .expect("full-history fork should accept explicit service tier");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let snapshot = manager
        .get_thread(parse_agent_id(&result.agent_id))
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(
        snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[test_case::test_case(false; "inherited_preference")]
#[test_case::test_case(true; "explicit_override")]
#[tokio::test]
async fn multi_agent_v2_full_history_fork_accepts_explicit_service_tier(explicit: bool) {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        task_name: String,
    }

    let (mut session, turn) = make_session_and_context().await;
    let mut turn = turn
        .with_model("gpt-5.5".to_string(), &session.services.models_manager)
        .await;
    let mut config = (*turn.config).clone();
    config.service_tier = (!explicit).then(|| ServiceTier::Fast.request_value().to_string());
    config.agent_allow_history_forks = true;
    config.multi_agent_v2.expose_spawn_agent_service_tier = true;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let service_tier = turn.config.service_tier.clone();
    update_turn_settings_for_test(&mut turn, |settings| {
        update_selected_settings_for_test(settings, |selected| {
            selected.service_tier = service_tier;
        });
    });
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "fork_with_tier",
                "fork_turns": "all",
                "service_tier": explicit.then_some(ServiceTier::Fast.request_value())
            })),
        ))
        .await
        .expect("multi-agent v2 full-history fork should accept explicit service tier");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(
            session.thread_id,
            &turn.session_source,
            result.task_name.as_str(),
        )
        .await
        .expect("spawned task name should resolve");
    let snapshot = manager
        .get_thread(child_thread_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(
        snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect with the default service tier",
                "task_message": "inspect with the default service tier",
                "task_name": "fork_with_explicit_tier",
                "fork_turns": "all",
                "service_tier": "default"
            })),
        ))
        .await
        .expect("explicit tier should reach the shared child-spawn path");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, &result.task_name)
        .await
        .expect("overridden child task should resolve");
    let snapshot = manager
        .get_thread(child_thread_id)
        .await
        .expect("overridden child should exist")
        .config_snapshot()
        .await;
    assert_eq!(snapshot.service_tier.as_deref(), Some("default"));
}

#[tokio::test]
async fn multi_agent_v2_spawn_without_history_allows_agent_type_override() {
    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;
    let parent_provider_id = turn.config.model_provider_id.clone();

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "fresh_agent",
                "agent_type": role_name,
                "fork_turns": "none"
            })),
        ))
        .await
        .expect("fresh agent should allow agent_type overrides");
    let (content, _) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert_eq!(result["task_name"], "/root/fresh_agent");
    let agent_id = manager
        .captured_ops()
        .into_iter()
        .map(|(thread_id, _)| thread_id)
        .find(|thread_id| *thread_id != root.thread_id)
        .expect("spawned agent should receive an op");
    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(snapshot.model, "gpt-5-role-override");
    assert_eq!(snapshot.model_provider_id, parent_provider_id);
    assert_eq!(snapshot.reasoning_effort, Some(ReasoningEffort::Minimal));
}

#[tokio::test]
async fn spawn_agent_returns_agent_id_without_task_name() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");

    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::clone(&root.thread.session),
            root.thread.session.new_default_turn().await,
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");

    assert!(result["agent_id"].is_string());
    assert!(result.get("task_name").is_none());
    assert!(result.get("nickname").is_some());
    assert_eq!(result.get("task_path"), Some(&json!(null)));
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_spawn_requires_task_name() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "task_message": "inspect this repo"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("missing task_name should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("missing task_name should surface as a model-facing error");
    };
    assert!(message.contains("missing field `task_name`"));
}

#[tokio::test]
async fn multi_agent_v2_spawn_requires_task_message() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "task_name": "worker"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("missing task_message should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("missing task_message should surface as a model-facing error");
    };
    assert_eq!(
        message,
        "task_message is required when message_delivery is encrypted_with_audit"
    );
}

#[tokio::test]
async fn multi_agent_v2_spawn_rejects_empty_task_message() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "encrypted-spawn-message",
            "task_message": "   ",
            "task_name": "worker"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("empty task_message should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("empty task_message should surface as a model-facing error");
    };
    assert!(message.contains("task_message must not be empty"));
}

#[tokio::test]
async fn multi_agent_v2_spawn_rejects_legacy_items_field() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "task_message": "inspect this repo",
            "items": [{"type": "text", "text": "inspect this repo"}],
            "task_name": "worker"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("legacy items field should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("legacy items field should surface as a model-facing error");
    };
    assert!(message.contains("unknown field `items`"));
}

#[tokio::test]
async fn spawn_agent_errors_when_manager_dropped() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "hello"})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("spawn should fail without a manager");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("collab manager unavailable".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_spawn_returns_path_and_send_message_accepts_relative_path() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        task_name: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    // V2 tools and model context must use the controller's tree, even when the
    // caller's local runtime has no registry entries.
    session.services.local_agent_runtime = crate::agent::LocalAgentControl::default().runtime;

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "encrypted-spawn-message",
                "task_message": "inspect this repo",
                "task_name": "test_process"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(spawn_output);
    let spawn_result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn result should parse");
    assert_eq!(spawn_result.task_name, "/root/test_process");
    assert_eq!(spawn_result.nickname, None);

    let child_thread_id = session
        .services
        .agent_control
        .resolve(
            session.thread_id,
            turn.parent_thread_id,
            &turn.session_source,
            "test_process",
        )
        .await
        .expect("relative path should resolve");
    let child_snapshot = manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(
        child_snapshot.session_source.get_agent_path().as_deref(),
        Some("/root/test_process")
    );
    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == child_thread_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == AgentPath::root()
                        && communication.recipient.as_str() == "/root/test_process"
                        && communication.other_recipients.is_empty()
                        && communication.content == "inspect this repo"
                        && communication.encrypted_content.as_deref() == Some("encrypted-spawn-message")
                        && communication.trigger_turn
            )
    }));

    let step_context = StepContext::for_test(Arc::clone(&turn));
    let world_state = session
        .build_world_state_for_step(&step_context, /*new_window*/ true)
        .await
        .expect("world state should build");
    assert_eq!(
        world_state.render_full().0.into_object()["environments"]["subagents"],
        json!(r#"<agent name="/root/test_process" />"#),
    );

    SendMessageHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "send_message",
            function_payload(json!({
                "target": "test_process",
                "message": "encrypted-send-message",
                "task_message": "send audit message"
            })),
        ))
        .await
        .expect("send_message should accept v2 path");

    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == child_thread_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == AgentPath::root()
                        && communication.recipient.as_str() == "/root/test_process"
                        && communication.other_recipients.is_empty()
                        && communication.content == "send audit message"
                        && communication.encrypted_content.as_deref() == Some("encrypted-send-message")
                        && !communication.trigger_turn
            )
    }));
}

#[tokio::test]
async fn multi_agent_v2_spawn_rejects_legacy_fork_context() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let err = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker",
                "fork_context": true
            })),
        ))
        .await
        .err()
        .expect("legacy fork_context should be rejected");

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "fork_context is not supported in MultiAgentV2; use fork_turns instead".to_string()
        )
    );
}

#[test_case::test_case("banana"; "invalid string")]
#[test_case::test_case("0"; "zero turns")]
#[tokio::test]
async fn multi_agent_v2_spawn_rejects_invalid_fork_turns_string(fork_turns: &str) {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let err = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker",
                "fork_turns": fork_turns
            })),
        ))
        .await
        .err()
        .expect("invalid fork_turns should be rejected");

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "fork_turns must be `none`, `all`, or a positive integer string".to_string()
        )
    );
}

#[tokio::test]
async fn multi_agent_v2_send_message_accepts_root_target_from_child() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    session
        .services
        .local_agent_runtime
        .register_session_root(root.thread_id, /*current_parent_thread_id*/ None);

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.parent_thread_id = Some(root.thread_id);
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path.clone()),
        agent_nickname: None,
        agent_role: None,
    });

    SendMessageHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "send_message",
            function_payload(json!({
                "target": "/root",
                "message": "encrypted-done",
                "task_message": "done"
            })),
        ))
        .await
        .expect("send_message should accept the root agent path");

    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == root.thread_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == child_path
                        && communication.recipient == AgentPath::root()
                        && communication.other_recipients.is_empty()
                        && communication.content == "done"
                        && communication.encrypted_content.as_deref() == Some("encrypted-done")
                        && !communication.trigger_turn
            )
    }));
}

#[tokio::test]
async fn multi_agent_v2_followup_task_rejects_root_target_from_child() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    session
        .services
        .local_agent_runtime
        .register_session_root(root.thread_id, /*current_parent_thread_id*/ None);

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.parent_thread_id = Some(root.thread_id);
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path),
        agent_nickname: None,
        agent_role: None,
    });

    let Err(err) = FollowupTaskHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "followup_task",
            function_payload(json!({
                "target": "/root",
                "message": "run this",
                "task_message": "run this",
            })),
        ))
        .await
    else {
        panic!("followup_task should reject the root target");
    };

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Follow-up tasks can't target the root agent".to_string()
        )
    );
    let root_ops = manager
        .captured_ops()
        .into_iter()
        .filter_map(|(id, op)| (id == root.thread_id).then_some(op))
        .collect::<Vec<_>>();
    assert!(!root_ops.iter().any(|op| matches!(op, Op::Interrupt)));
    assert!(
        !root_ops
            .iter()
            .any(|op| matches!(op, Op::InterAgentCommunication { .. }))
    );
}

#[tokio::test]
async fn multi_agent_v2_list_agents_returns_completed_status() {
    let (mut session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow V2 before starting its owner");
    set_turn_config(&mut turn, config);
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let child_thread = manager
        .get_thread(agent_id)
        .await
        .expect("child thread should exist");
    wait_for_agent_turn_started(child_thread.as_ref()).await;

    SendMessageHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "send_message",
            function_payload(json!({
                "target": "worker",
                "message": "opaque follow-up",
                "task_message": "review the tests"
            })),
        ))
        .await
        .expect("audited send_message should succeed");
    let audited_list_output = ListAgentsHandlerV2
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should expose the audited update");
    let (audited_list_content, _) = expect_text_output(audited_list_output);
    let audited_list: ListAgentsResult =
        serde_json::from_str(&audited_list_content).expect("list_agents result should be json");
    let audited_worker = audited_list
        .agents
        .iter()
        .find(|agent| agent.agent_name == "/root/worker")
        .expect("worker agent should be listed");
    assert_eq!(
        audited_worker.last_task_message.as_deref(),
        Some("review the tests")
    );

    SendMessageHandlerV2::new(MultiAgentMessageDelivery::Encrypted)
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "send_message",
            function_payload(json!({
                "target": "worker",
                "message": "opaque encrypted-only follow-up"
            })),
        ))
        .await
        .expect("encrypted-only send_message should succeed");

    let child_turn = child_thread.session.new_default_turn().await;
    publish_agent_turn_started(child_thread.as_ref(), child_turn.as_ref()).await;
    timeout(
        Duration::from_secs(5),
        child_thread.session.send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ),
    )
    .await
    .expect("child completion delivery");
    wait_for_agent_status(
        child_thread.as_ref(),
        &AgentStatus::Completed(Some("done".to_string())),
    )
    .await;

    let output = ListAgentsHandlerV2
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let logged: serde_json::Value =
        serde_json::from_str(&output.log_output()).expect("full roster audit");
    assert_eq!(
        logged["agents"][1]["agent_status"],
        json!({"completed": "done"})
    );
    let (content, success) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    let agent_names = result
        .agents
        .iter()
        .map(|agent| agent.agent_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(agent_names, vec!["/root", "/root/worker"]);
    let worker = result
        .agents
        .iter()
        .find(|agent| agent.agent_name == "/root/worker")
        .expect("worker agent should be listed");
    assert_eq!(worker.agent_status, json!("completed"));
    assert_eq!(worker.last_task_message, None);
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_list_agents_filters_by_relative_path_prefix() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config.clone());
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    let researcher_path = AgentPath::from_string("/root/researcher".to_string()).expect("path");
    let worker_path = AgentPath::from_string("/root/researcher/worker".to_string()).expect("path");
    session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            config.clone(),
            vec![ResolvedUserInput::text("research".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(researcher_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("researcher agent should spawn");
    session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            config,
            vec![ResolvedUserInput::text("build".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 2,
                agent_path: Some(worker_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker agent should spawn");

    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(researcher_path),
        agent_nickname: None,
        agent_role: None,
    });

    let output = ListAgentsHandlerV2
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "list_agents",
            function_payload(json!({
                "path_prefix": "worker"
            })),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].agent_name, worker_path.as_str());
}

#[tokio::test]
async fn multi_agent_v2_list_agents_omits_closed_agents() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .close_agent(agent_id)
        .await
        .expect("close_agent should succeed");

    let output = ListAgentsHandlerV2
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].agent_name, "/root");
}

#[tokio::test]
async fn multi_agent_v2_list_agents_keeps_interrupted_resident_agents() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let agent_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata should exist")
        .agent_path
        .expect("worker path should exist");
    let interrupt_output = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "worker"})),
        ))
        .await
        .expect("interrupt_agent should succeed");
    let _ = expect_text_output(interrupt_output);

    let output = ListAgentsHandlerV2
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    assert_eq!(result.agents.len(), 2);
    assert_eq!(result.agents[0].agent_name, "/root");
    assert_eq!(result.agents[1].agent_name, agent_path.as_str());
}

#[tokio::test]
async fn multi_agent_v2_send_message_rejects_legacy_items_field() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let invocation = invocation(
        session,
        turn,
        "send_message",
        function_payload(json!({
            "target": agent_id.to_string(),
            "items": [
                {"type": "mention", "name": "drive", "path": "app://google_drive"},
                {"type": "text", "text": "read the folder"}
            ]
        })),
    );

    let Err(err) = SendMessageHandlerV2::default().handle(invocation).await else {
        panic!("legacy items field should be rejected in v2");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("legacy items field should surface as a model-facing error");
    };
    assert!(message.contains("unknown field `items`"));
}

#[tokio::test]
async fn multi_agent_v2_send_message_rejects_interrupt_parameter() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");

    let invocation = invocation(
        session,
        turn,
        "send_message",
        function_payload(json!({
            "target": agent_id.to_string(),
            "message": "continue",
            "task_message": "continue",
            "interrupt": true
        })),
    );

    let Err(err) = SendMessageHandlerV2::default().handle(invocation).await else {
        panic!("send_message interrupt parameter should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("expected model-facing parse error");
    };
    assert!(message.starts_with(
        "failed to parse function arguments: unknown field `interrupt`, expected one of `target`, `message`, `task_message`"
    ));

    let ops = manager.captured_ops();
    let ops_for_agent: Vec<&Op> = ops
        .iter()
        .filter_map(|(id, op)| (*id == agent_id).then_some(op))
        .collect();
    assert!(!ops_for_agent.iter().any(|op| matches!(op, Op::Interrupt)));
    assert!(!ops_for_agent.iter().any(|op| matches!(
        op,
        Op::InterAgentCommunication { communication, .. }
            if communication.author == AgentPath::root()
                && communication.recipient.as_str() == "/root/worker"
                && communication.other_recipients.is_empty()
                && communication.content.is_empty()
                && communication.encrypted_content.as_deref() == Some("continue")
                && !communication.trigger_turn
    )));
}

#[tokio::test]
async fn multi_agent_v2_followup_task_completion_notifies_parent_on_every_turn() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    // Production spawn_agent calls happen after the parent turn has resolved
    // and stored its runtime; mirror that before using the synthetic handler.
    root.thread.session.new_default_turn().await;
    root.thread.ensure_rollout_materialized().await;
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let thread = manager
        .get_thread(agent_id)
        .await
        .expect("worker thread should exist");
    let worker_path = AgentPath::try_from("/root/worker").expect("worker path");

    let first_turn = thread.session.new_default_turn().await;
    publish_agent_turn_started(thread.as_ref(), first_turn.as_ref()).await;
    timeout(
        Duration::from_secs(5),
        thread.session.send_event(
            first_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: first_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("first done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ),
    )
    .await
    .expect("first child completion delivery");
    let first_notification = format_inter_agent_completion_message(
        AgentPath::root(),
        worker_path.clone(),
        &AgentStatus::Completed(Some("first done".to_string())),
    )
    .expect("completed status should render");
    wait_for_parent_completion_messages(
        &root.thread,
        &worker_path,
        std::slice::from_ref(&first_notification),
    )
    .await;

    FollowupTaskHandlerV2::default()
        .handle(invocation(
            session,
            turn,
            "followup_task",
            function_payload(json!({
                "target": agent_id.to_string(),
                "message": "continue",
                "task_message": "continue the task",
            })),
        ))
        .await
        .expect("followup_task should succeed");

    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == agent_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == AgentPath::root()
                        && communication.recipient == worker_path
                        && communication.content == "continue the task"
                        && communication.encrypted_content.as_deref() == Some("continue")
                        && communication.trigger_turn
            )
    }));

    let second_turn = thread.session.new_default_turn().await;
    publish_agent_turn_started(thread.as_ref(), second_turn.as_ref()).await;
    timeout(
        Duration::from_secs(5),
        thread.session.send_event(
            second_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: second_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("second done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ),
    )
    .await
    .expect("second child completion delivery");

    let second_notification = format_inter_agent_completion_message(
        AgentPath::root(),
        worker_path.clone(),
        &AgentStatus::Completed(Some("second done".to_string())),
    )
    .expect("completed status should render");
    wait_for_parent_completion_messages(
        &root.thread,
        &worker_path,
        &[first_notification, second_notification],
    )
    .await;
}

#[tokio::test]
async fn multi_agent_v2_followup_task_rejects_legacy_items_field() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let invocation = invocation(
        session,
        turn,
        "followup_task",
        function_payload(json!({
            "target": agent_id.to_string(),
            "items": [{"type": "text", "text": "continue"}],
        })),
    );

    let Err(err) = FollowupTaskHandlerV2::default().handle(invocation).await else {
        panic!("legacy items field should be rejected in v2");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("legacy items field should surface as a model-facing error");
    };
    assert!(message.contains("unknown field `items`"));
}

#[tokio::test]
async fn multi_agent_v2_interrupted_turn_does_not_notify_parent() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let thread = manager
        .get_thread(agent_id)
        .await
        .expect("worker thread should exist");

    let aborted_turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            aborted_turn.as_ref(),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some(aborted_turn.sub_id.clone()),
                client_turn_id: None,
                started_at: None,
                reason: TurnAbortReason::Interrupted,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
        )
        .await;

    let notifications = manager
        .captured_ops()
        .into_iter()
        .filter_map(|(id, op)| {
            (id == root.thread_id)
                .then_some(op)
                .and_then(|op| match op {
                    Op::InterAgentCommunication { communication, .. }
                        if communication.author.as_str() == "/root/worker"
                            && communication.recipient == AgentPath::root()
                            && communication.other_recipients.is_empty()
                            && !communication.trigger_turn =>
                    {
                        Some(communication.content)
                    }
                    _ => None,
                })
        })
        .collect::<Vec<_>>();

    assert_eq!(notifications, Vec::<String>::new());
}

#[tokio::test]
async fn multi_agent_v2_spawn_omits_agent_id_when_named() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "test_process"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");

    assert!(result.get("agent_id").is_none());
    assert_eq!(result["task_name"], "/root/test_process");
    assert!(result.get("nickname").is_none());
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_spawn_surfaces_task_name_validation_errors() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "task_message": "inspect this repo",
            "task_name": "BadName"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("invalid agent name should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "agent_name must use only lowercase letters, digits, and underscores".to_string()
        )
    );
}

// TODO(anp): Restore this test on Linux once sandbox helpers work inside test microVMs.
#[cfg_attr(target_os = "linux", ignore)]
#[tokio::test]
async fn spawn_agent_reapplies_runtime_sandbox_after_role_config() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (_session, mut initial_turn) = make_session_and_context().await;
    let server = core_test_support::responses::start_mock_server().await;
    let sandbox_runtime = core_test_support::test_codex::test_codex()
        .build_with_auto_env(&server)
        .await
        .expect("sandbox-capable test environment should start");
    let environment_manager = sandbox_runtime.thread_manager.environment_manager();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        built_in_model_providers(/*openai_base_url*/ None)["openai"].clone(),
        initial_turn.config.codex_home.to_path_buf(),
        Arc::clone(&environment_manager),
    );
    let expected_profile = initial_turn
        .config
        .permissions
        .effective_permission_profile();
    let (mut expected_file_system_sandbox_policy, expected_network_sandbox_policy) =
        expected_profile.to_runtime_permissions();
    expected_file_system_sandbox_policy
        .entries
        .push(FileSystemSandboxEntry {
            path: FileSystemPath::GlobPattern {
                pattern: "**/.env".to_string(),
            },
            // TODO(anp): Configure this fixture with the elevated Windows backend so it can
            // enforce denied reads while reapplying the owner's restrictive policy.
            access: if cfg!(windows) {
                FileSystemAccessMode::Read
            } else {
                FileSystemAccessMode::Deny
            },
            missing_path_behavior: None,
        });
    let expected_permission_profile = PermissionProfile::from_runtime_permissions_with_enforcement(
        expected_profile.enforcement(),
        &expected_file_system_sandbox_policy,
        expected_network_sandbox_policy,
    );
    let mut config = (*initial_turn.config).clone();
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    config
        .permissions
        .set_permission_profile(PermissionProfile::Disabled)
        .expect("test setup should allow updating permission profile");
    set_turn_config(&mut initial_turn, config);
    let role_name = install_role_with_model_override(&mut initial_turn).await;
    let mut role_config = (*initial_turn.config).clone();
    crate::agent::role::apply_role_to_config(&mut role_config, Some(role_name.as_str()))
        .await
        .expect("non-empty role config should apply");
    let root = manager
        .start_thread(StartThreadOptions::new((*initial_turn.config).clone()))
        .await
        .expect("root thread should start");
    let session = Arc::clone(&root.thread.session);
    let mut turn = root.thread.session.new_default_turn().await;
    let _environment_guard;
    {
        let turn = Arc::get_mut(&mut turn).expect("turn should be uniquely owned");
        let mut config = (*turn.config).clone();
        config
            .permissions
            .approval_policy
            .set(AskForApproval::OnRequest)
            .expect("approval policy should be set");
        set_turn_config(turn, config);
        let TurnEnvironmentState::Ready(environment) = turn
            .initial_environments
            .environments
            .first_mut()
            .expect("parent environment should exist")
        else {
            panic!("parent environment should be ready");
        };
        let (attachment, guard, _) = EnvironmentAttachment::new(
            &environment.selection.environment_id,
            environment_manager
                .default_environment()
                .expect("sandbox-capable test environment should exist"),
        );
        _environment_guard = guard;
        environment.attachment = attachment;
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(expected_permission_profile.clone());
        environment.config_origin = EnvironmentConfigOrigin::Owner;
        assert_ne!(
            expected_permission_profile,
            turn.config.permissions.effective_permission_profile(),
            "test requires an environment profile that differs from the thread profile"
        );
    }
    assert_ne!(
        role_config.permissions.effective_permission_profile(),
        expected_permission_profile,
        "role config must discard the runtime permission override before it is reapplied"
    );

    let invocation = invocation(
        session,
        turn,
        "spawn_agent",
        function_payload(json!({
            "message": "await this command",
            "agent_type": role_name
        })),
    );
    let output = SpawnAgentHandler::default()
        .handle(invocation)
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let agent_id = parse_agent_id(&result.agent_id);
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );

    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(snapshot.approval_policy, AskForApproval::OnRequest);
    assert_eq!(snapshot.approvals_reviewer, ApprovalsReviewer::AutoReview);
    assert_eq!(snapshot.permission_profile, expected_permission_profile);
    let child_thread = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist");
    let child_turn = child_thread.session.new_default_turn().await;
    assert_eq!(
        child_turn.permission_profile().file_system_sandbox_policy(),
        expected_file_system_sandbox_policy
    );
    assert_eq!(
        child_turn.network_sandbox_policy(),
        expected_network_sandbox_policy
    );
    assert_eq!(child_turn.permission_profile(), expected_permission_profile);
    assert_ne!(
        child_turn.config.permissions.permission_profile(),
        &expected_permission_profile
    );
}

#[tokio::test]
async fn spawn_agent_rejects_when_depth_limit_exceeded() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());

    let max_depth = turn.config.agent_max_depth;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: max_depth,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "hello"})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("spawn should fail when depth limit exceeded");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Agent depth limit reached. Solve the task yourself.".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_allows_depth_up_to_configured_max_depth() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();

    let mut config = (*turn.config).clone();
    config.agent_max_depth = DEFAULT_AGENT_MAX_DEPTH + 1;
    let root = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("root thread should start");
    let session = Arc::clone(&root.thread.session);
    let mut turn = root.thread.session.new_default_turn().await;
    Arc::get_mut(&mut turn)
        .expect("turn should be uniquely owned")
        .session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: DEFAULT_AGENT_MAX_DEPTH,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        session,
        turn,
        "spawn_agent",
        function_payload(json!({"message": "hello"})),
    );
    let output = SpawnAgentHandler::default()
        .handle(invocation)
        .await
        .expect("spawn should succeed within configured depth");
    let (content, success) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert!(!result.agent_id.is_empty());
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_spawn_agent_ignores_configured_max_depth() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        task_name: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config.agent_max_depth = 1;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    set_turn_config(&mut turn, config);
    let parent_path = AgentPath::try_from("/root/parent").expect("agent path");
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(parent_path),
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "hello",
            "task_message": "hello",
            "task_name": "child",
            "fork_turns": "none"
        })),
    );
    let output = SpawnAgentHandlerV2::default()
        .handle(invocation)
        .await
        .expect("multi-agent v2 spawn should ignore max depth");
    let (content, success) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert_eq!(result.task_name, "/root/parent/child");
    assert_eq!(result.nickname, None);
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn send_input_rejects_empty_message() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({"target": ThreadId::new().to_string(), "message": ""})),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("empty message should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("Empty message can't be sent to an agent".to_string())
    );
}

#[tokio::test]
async fn send_input_rejects_when_message_and_items_are_both_set() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({
            "target": ThreadId::new().to_string(),
            "message": "hello",
            "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
        })),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("message+items should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Provide either message or items, but not both".to_string()
        )
    );
}

#[tokio::test]
async fn send_input_rejects_invalid_id() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({"target": "id:not-a-uuid", "message": "hi"})),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("invalid id should be rejected");
    };
    let FunctionCallError::RespondToModel(msg) = err else {
        panic!("expected respond-to-model error");
    };
    assert!(msg.starts_with("invalid agent UUID \"not-a-uuid\":"));
}

#[tokio::test]
async fn send_input_reports_missing_agent() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let parent = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("parent thread should start");
    let agent_id = ThreadId::new();
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "send_input",
        function_payload(json!({"target": agent_id.to_string(), "message": "hi"})),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("missing agent should be reported");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(format!("agent with id {agent_id} not found"))
    );
}

#[tokio::test]
async fn send_input_interrupts_before_prompt() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "send_input",
        function_payload(json!({
            "target": agent_id.to_string(),
            "message": "hi",
            "interrupt": true
        })),
    );
    SendInputHandler
        .handle(invocation)
        .await
        .expect("send_input should succeed");
    let thread = manager
        .get_thread(agent_id)
        .await
        .expect("child thread should remain live");

    let ops = manager.captured_agent_operations();
    let ops_for_agent: Vec<&CapturedAgentOperation> = ops
        .iter()
        .filter_map(|(id, op)| (*id == agent_id).then_some(op))
        .collect();
    assert_eq!(ops_for_agent.len(), 2);
    assert!(matches!(
        ops_for_agent[0],
        CapturedAgentOperation::Interrupt
    ));
    assert!(matches!(
        ops_for_agent[1],
        CapturedAgentOperation::AgentInput {
            presentation: codex_protocol::protocol::AgentInputPresentation::AttributedInput {
                attribution,
                input,
            },
            ..
        }
            if attribution.sender.thread_id == parent.thread_id
                && attribution.recipient.thread_id == agent_id
                && input == &[UserInput::Text {
                text: "hi".to_string(),
                text_elements: Vec::new(),
            }]
    ));
    wait_for_recorded_agent_input(
        thread.as_ref(),
        parent.thread_id,
        &[UserInput::Text {
            text: "hi".to_string(),
            text_elements: Vec::new(),
        }],
    )
    .await;

    let _ = thread
        .submit(Op::Shutdown)
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn send_input_cannot_interrupt_parent() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let child = manager
        .get_thread(agent_id)
        .await
        .expect("child thread should exist");
    let invocation = invocation(
        Arc::clone(&child.session),
        child.session.new_default_turn().await,
        "send_input",
        function_payload(json!({
            "target": parent.thread_id.to_string(),
            "message": "stop",
            "interrupt": true
        })),
    );

    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("sending must not grant parent lifecycle authority");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "an agent can interrupt only its descendants, not its parent or peers".to_string()
        )
    );
    assert!(
        !manager
            .captured_ops()
            .iter()
            .any(|(thread_id, op)| *thread_id == parent.thread_id && matches!(op, Op::Interrupt)),
        "the parent must remain untouched when reverse interruption is rejected"
    );

    let _ = child
        .submit(Op::Shutdown)
        .await
        .expect("child shutdown should submit");
    let _ = parent
        .thread
        .submit(Op::Shutdown)
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn send_input_accepts_structured_items() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "send_input",
        function_payload(json!({
            "target": agent_id.to_string(),
            "items": [
                {"type": "mention", "name": "drive", "path": "app://google_drive"},
                {"type": "text", "text": "read the folder"}
            ]
        })),
    );
    SendInputHandler
        .handle(invocation)
        .await
        .expect("send_input should succeed");
    let thread = manager
        .get_thread(agent_id)
        .await
        .expect("child thread should remain live");

    wait_for_recorded_agent_input(
        thread.as_ref(),
        parent.thread_id,
        &[
            UserInput::Mention {
                name: "drive".to_string(),
                path: "app://google_drive".to_string(),
            },
            UserInput::Text {
                text: "read the folder".to_string(),
                text_elements: Vec::new(),
            },
        ],
    )
    .await;

    let _ = thread
        .submit(Op::Shutdown)
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn send_input_mailbox_hints_when_receiver_is_unloaded() {
    let (_session, turn) = make_session_and_context().await;
    let mut config = turn.config.as_ref().clone();
    config
        .features
        .enable(Feature::Collab)
        .expect("test config should allow V1 collaboration");
    config
        .features
        .disable(Feature::MultiAgentV2)
        .expect("test config should disable V2 collaboration");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("test config should allow mailbox storage");
    let state_db = init_state_db(&config).await;
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        state_db,
    );
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let child = manager
        .get_thread(agent_id)
        .await
        .expect("child should be loaded before persistence");
    child
        .session
        .abort_all_tasks(TurnAbortReason::Interrupted)
        .await;
    child
        .session
        .inject_no_new_turn(
            vec![ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "materialize mailbox receiver".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
            None,
        )
        .await;
    child
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    child
        .session
        .flush_rollout()
        .await
        .expect("child rollout should flush");
    let removed = manager
        .remove_thread(&agent_id)
        .await
        .expect("child should be removable");
    removed
        .submit(Op::Shutdown {})
        .await
        .expect("removed child should shut down");
    removed.wait_until_terminated().await;
    assert_eq!(
        manager.agent_control().get_status(agent_id).await,
        AgentStatus::NotFound
    );

    let parent_session = Arc::clone(&parent.thread.session);
    let parent_turn = parent_session.new_default_turn().await;
    assert!(
        parent_session.begin_agent_response_turn(&parent_turn.sub_id),
        "parent turn should become active"
    );
    let Err(err) = SendInputHandler
        .handle(invocation(
            Arc::clone(&parent_session),
            Arc::clone(&parent_turn),
            "send_input",
            function_payload(json!({
                "target": agent_id.to_string(),
                "message": "receiver must be loaded for direct delivery",
            })),
        ))
        .await
    else {
        panic!("direct input should reject the unloaded receiver");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(format!(
            "agent with id {agent_id} is unloaded; use resume_agent to load it"
        ))
    );
    let output = SendInputHandler
        .handle(invocation(
            parent_session,
            parent_turn,
            "send_input",
            function_payload(json!({
                "target": agent_id.to_string(),
                "message": "read this when resumed",
                "w": "fz"
            })),
        ))
        .await
        .expect("mailbox acceptance should succeed");
    let (content, success) = expect_text_output(output);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&content).expect("mailbox result should be json"),
        json!({
            "status": "mailboxAccepted",
            "hint": "Mail saved; receiver not loaded. Use resume_agent first."
        })
    );
    assert_eq!(success, Some(true));
    assert!(
        manager.get_thread(agent_id).await.is_err(),
        "mailbox acceptance must not load the receiver"
    );

    let _ = parent
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn resume_agent_rejects_invalid_id() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": "id:not-a-uuid"})),
    );
    let Err(err) = ResumeAgentHandler.handle(invocation).await else {
        panic!("invalid id should be rejected");
    };
    let FunctionCallError::RespondToModel(msg) = err else {
        panic!("expected respond-to-model error");
    };
    assert!(msg.starts_with("invalid agent UUID \"not-a-uuid\":"));
}

#[tokio::test]
async fn resume_agent_reports_missing_agent() {
    let home = tempfile::tempdir().expect("owned resume-test home");
    let mut config = crate::config::ConfigBuilder::without_managed_config_for_tests()
        .codex_home(home.path().to_path_buf())
        .harness_overrides(crate::config::ConfigOverrides {
            model: Some("gpt-5.5".to_string()),
            cwd: Some(home.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await
        .expect("resume-test configuration");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("durable lookup");
    let state = init_state_db(&config).await.expect("resume-test database");
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        Some(state),
    );
    let parent = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("parent thread should start");
    let agent_id = ThreadId::new();
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );
    let Err(err) = ResumeAgentHandler.handle(invocation).await else {
        panic!("missing agent should be reported");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(format!("agent with id {agent_id} not found"))
    );
}

#[test_case::test_case(true; "owned_live_child")]
#[test_case::test_case(false; "foreign_live_root_is_rejected")]
#[tokio::test]
async fn resume_agent_only_reuses_agents_owned_by_current_root(owned: bool) {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let agent_id = if owned {
        spawn_idle_v1_child(&parent.thread, config).await
    } else {
        manager
            .start_thread(StartThreadOptions::new(config))
            .await
            .expect("independent live root")
            .thread_id
    };
    let thread = manager.get_thread(agent_id).await.expect("live target");
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );

    let output = ResumeAgentHandler.handle(invocation).await;
    if owned {
        let (content, success) = expect_text_output(output.expect("owned resume succeeds"));
        let result: serde_json::Value =
            serde_json::from_str(&content).expect("resume_agent result should be json");
        assert_eq!(result["status"], json!("idle"));
        assert_eq!(success, Some(true));
    } else {
        assert_eq!(
            output.err().expect("a live foreign root cannot be adopted"),
            FunctionCallError::RespondToModel(format!("agent with id {agent_id} not found"))
        );
        assert_eq!(thread.session_source.parent_thread_id(), None);
    }

    let mut thread_ids = manager.list_thread_ids().await;
    thread_ids.sort_by_key(ToString::to_string);
    let mut expected_thread_ids = vec![parent.thread_id, agent_id];
    expected_thread_ids.sort_by_key(ToString::to_string);
    assert_eq!(thread_ids, expected_thread_ids);

    thread.shutdown_and_wait().await.expect("shut down target");
}

#[tokio::test]
async fn v1_completion_adoption_preserves_terminal_transitions_without_granting_tool_access() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("parent thread should start");
    let child = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("independently resumed child thread should be live");
    let child_thread_id = child.thread_id;
    let parent_session = parent.thread.session.clone();
    let child_turn = child.thread.session.new_default_turn().await;
    publish_agent_turn_started(child.thread.as_ref(), child_turn.as_ref()).await;

    let owner = parent_session
        .services
        .local_agent_runtime
        .control(parent_session.session_id());
    let adoption_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: parent.thread_id,
        depth: 1,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });
    assert_eq!(
        owner
            .ensure_native_v1_completion_watcher(&child.thread, adoption_source.clone())
            .await
            .expect("bind future completion to the parent"),
        crate::agent::control::CompletionParentAdoption::Adopted
    );
    publish_agent_turn_started(child.thread.as_ref(), child_turn.as_ref()).await;
    child
        .thread
        .session
        .send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: child_turn.turn_metadata_state.root_turn_id(),
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("child done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    let second_child_turn = child.thread.session.new_history_only_turn().await;
    publish_agent_turn_started(child.thread.as_ref(), second_child_turn.as_ref()).await;
    assert_eq!(
        owner
            .ensure_native_v1_completion_watcher(&child.thread, adoption_source)
            .await
            .expect("repeated binding should succeed"),
        crate::agent::control::CompletionParentAdoption::AlreadyBoundToCaller
    );
    let foreign_resume = invocation(
        parent_session.clone(),
        parent_session.new_history_only_turn().await,
        "resume_agent",
        function_payload(json!({"id": child_thread_id.to_string()})),
    );
    assert!(matches!(
        ResumeAgentHandler.handle(foreign_resume).await,
        Err(FunctionCallError::RespondToModel(message))
            if message == format!("agent with id {child_thread_id} not found")
    ));
    assert!(owner.get_agent_metadata(child_thread_id).is_none());

    timeout(Duration::from_secs(5), async {
        loop {
            if subagent_notification_texts(parent_session.as_ref())
                .await
                .len()
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completion should reach the adopting parent");
    assert_eq!(
        subagent_notification_texts(parent_session.as_ref()).await,
        vec![format_subagent_notification_message(
            AgentContextIdentity::Canonical {
                agent_id: child_thread_id,
            },
            &AgentStatus::Completed(Some("child done".to_string())),
        )]
    );
}

#[tokio::test]
async fn resume_agent_observes_owned_live_v1_thread_without_losing_terminal_transitions() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("parent thread should start");
    let child_thread_id = spawn_idle_v1_child(&parent.thread, config).await;
    let child = manager
        .get_thread(child_thread_id)
        .await
        .expect("owned idle child should be live");
    let native_source = child.session_source.clone();
    let parent_session = parent.thread.session.clone();
    let child_turn = child.session.new_default_turn().await;
    publish_agent_turn_started(child.as_ref(), child_turn.as_ref()).await;

    let first_resume = tokio::spawn({
        let parent_session = Arc::clone(&parent_session);
        async move {
            let mut resume_invocation = invocation(
                Arc::clone(&parent_session),
                parent_session.new_history_only_turn().await,
                "resume_agent",
                function_payload(json!({"id": child_thread_id.to_string()})),
            );
            resume_invocation.call_id = "resume-1".into();
            ResumeAgentHandler.handle(resume_invocation).await
        }
    });
    timeout(Duration::from_secs(1), async {
        loop {
            let event = parent
                .thread
                .next_event()
                .await
                .expect("resume start event");
            if matches!(
                event.msg,
                EventMsg::ItemStarted(ref event)
                    if matches!(
                        event.item,
                        TurnItem::CollabAgentToolCall(ref item)
                            if item.tool == CollabAgentTool::ResumeAgent
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("live completion watcher should be installed before resume start is presented");
    publish_agent_turn_started(child.as_ref(), child_turn.as_ref()).await;
    child
        .session
        .send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: child_turn.turn_metadata_state.root_turn_id(),
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("child done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    first_resume
        .await
        .expect("first resume task should join")
        .expect("first resume should observe the owned live thread");

    let mut second_resume_invocation = invocation(
        parent_session.clone(),
        parent_session.new_history_only_turn().await,
        "resume_agent",
        function_payload(json!({"id": child_thread_id.to_string()})),
    );
    second_resume_invocation.call_id = "resume-2".into();
    ResumeAgentHandler
        .handle(second_resume_invocation)
        .await
        .expect("resume_agent should idempotently retain the live observation");

    assert_eq!(
        parent_session
            .services
            .local_agent_runtime
            .control(parent_session.session_id())
            .get_agent_metadata(child_thread_id)
            .and_then(|metadata| metadata.agent_id),
        Some(child_thread_id),
    );
    assert_eq!(child.session_source, native_source);

    timeout(Duration::from_secs(5), async {
        loop {
            if subagent_notification_texts(parent_session.as_ref())
                .await
                .len()
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completion should reach the observing parent");
    assert_eq!(
        subagent_notification_texts(parent_session.as_ref()).await,
        vec![format_subagent_notification_message(
            AgentContextIdentity::V1 {
                agent_id: child_thread_id,
                agent_ref: None,
                task_path: None,
                nickname: native_source.get_nickname(),
            },
            &AgentStatus::Completed(Some("child done".to_string())),
        )]
    );
}

#[tokio::test]
async fn resume_agent_owned_observation_prefers_a_new_active_turn_over_historical_completion() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("parent thread should start");
    let child_thread_id = spawn_idle_v1_child(&parent.thread, config).await;
    let child = manager
        .get_thread(child_thread_id)
        .await
        .expect("owned idle child should be live");
    let historical_turn = child
        .session
        .new_turn_with_default_settings("historical-turn".to_string(), Default::default())
        .await;
    let active_turn = child
        .session
        .new_turn_with_default_settings("active-turn".to_string(), Default::default())
        .await;
    publish_agent_turn_started(child.as_ref(), historical_turn.as_ref()).await;
    publish_agent_turn_started(child.as_ref(), active_turn.as_ref()).await;
    child
        .session
        .send_event(
            historical_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: historical_turn.sub_id.clone(),
                client_turn_id: None,
                root_turn_id: Some(historical_turn.root_turn_id()),
                last_agent_message: Some("historical result".to_string()),
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    let (snapshot, response_subscription) = child.session.subscribe_agent_responses();
    drop(response_subscription);
    assert_eq!(
        (
            snapshot.active_turn_id,
            snapshot.last_terminal,
            snapshot.status,
        ),
        (
            Some(active_turn.sub_id.clone()),
            Some((
                historical_turn.sub_id.clone(),
                AgentStatus::Completed(Some("historical result".to_string())).into(),
            )),
            AgentStatus::Running,
        )
    );

    let output = ResumeAgentHandler
        .handle(invocation(
            Arc::clone(&parent.thread.session),
            parent.thread.session.new_default_turn().await,
            "resume_agent",
            function_payload(json!({
                "id": child_thread_id.to_string(),
                "w": "f",
            })),
        ))
        .await
        .expect("resume_agent should observe the owned live thread");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("resume_agent result should be json");

    assert_eq!(
        (result["status"].clone(), success),
        (json!("running"), Some(true))
    );
}

#[tokio::test]
async fn resume_agent_restores_closed_agent_and_accepts_send_input() {
    let home = tempfile::tempdir().expect("owned resume-test home");
    let mut config = crate::config::ConfigBuilder::without_managed_config_for_tests()
        .codex_home(home.path().to_path_buf())
        .harness_overrides(crate::config::ConfigOverrides {
            model: Some("gpt-5.5".to_string()),
            cwd: Some(home.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await
        .expect("resume-test configuration");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("durable adoption");
    let state = init_state_db(&config).await.expect("resume-test database");
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        Some(state),
    );
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start adopting root");
    let thread = manager
        .resume_thread_with_history(
            config.clone(),
            InitialHistory::Forked(vec![RolloutItem::ResponseItem(
                ResponseItem::Message {
                    status: None,
                    encrypted_content: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "materialized".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                }
                .into(),
            )]),
            AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy")),
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    thread.thread.ensure_rollout_materialized().await;
    let _ = manager
        .agent_control()
        .shutdown_live_agent(agent_id)
        .await
        .expect("shutdown agent");
    assert_eq!(
        manager.agent_control().get_status(agent_id).await,
        AgentStatus::NotFound
    );
    let parent_session = Arc::clone(&parent.thread.session);
    let session = Arc::clone(&parent_session);
    let turn = session.new_default_turn().await;

    let resume_invocation = invocation(
        session.clone(),
        turn.clone(),
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );
    let output = ResumeAgentHandler
        .handle(resume_invocation)
        .await
        .expect("resume_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("resume_agent result should be json");
    assert_ne!(result["status"], json!("notFound"));
    assert_eq!(success, Some(true));

    let resumed_thread = manager
        .get_thread(agent_id)
        .await
        .expect("restored runtime");
    assert_eq!(
        resumed_thread.session.session_id(),
        parent_session.session_id(),
    );
    assert_eq!(
        resumed_thread.session_source().parent_thread_id(),
        Some(parent_session.thread_id()),
    );
    let control = parent_session
        .services
        .local_agent_runtime
        .control(parent_session.session_id());
    let identity = control
        .model_visible_agent_identity_for_version(
            codex_protocol::protocol::MultiAgentVersion::V1,
            agent_id,
        )
        .await
        .expect("adopted alias");
    let send_invocation = invocation(
        session,
        turn,
        "send_input",
        function_payload(json!({"target": agent_id.to_string(), "message": "hello"})),
    );
    let output = SendInputHandler
        .handle(send_invocation)
        .await
        .expect("send_input should succeed after resume");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("send_input result should be json");
    assert_eq!(result, json!({"status": "submitted"}));
    assert_eq!(success, Some(true));

    let admitted_turn_id = timeout(Duration::from_secs(5), async {
        loop {
            let (snapshot, subscription) = resumed_thread.session.subscribe_agent_responses();
            drop(subscription);
            if let Some(active_turn_id) = snapshot.active_turn_id {
                break active_turn_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("send_input should admit a target turn");
    let completion_turn = resumed_thread
        .session
        .new_turn_with_default_settings(admitted_turn_id, Default::default())
        .await;
    resumed_thread
        .session
        .send_event(
            completion_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: completion_turn.turn_metadata_state.root_turn_id(),
                turn_id: completion_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("standalone done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    timeout(Duration::from_secs(5), async {
        loop {
            if subagent_notification_texts(parent_session.as_ref())
                .await
                .len()
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("standalone completion should reach the adopting parent");
    assert_eq!(
        subagent_notification_texts(parent_session.as_ref()).await,
        vec![format_subagent_notification_message(
            identity,
            &AgentStatus::Completed(Some("standalone done".to_string())),
        )]
    );

    let _ = manager
        .agent_control()
        .shutdown_live_agent(agent_id)
        .await
        .expect("shutdown resumed agent");
}

#[tokio::test]
async fn live_adoption_reconciles_terminal_that_raced_observed_running_status() {
    let (_, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let child = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start child thread");
    let child_turn = child.thread.session.new_default_turn().await;
    publish_agent_turn_started(child.thread.as_ref(), child_turn.as_ref()).await;
    child
        .thread
        .session
        .send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                root_turn_id: Some(child_turn.root_turn_id()),
                started_at: None,
                last_agent_message: Some("completed during adoption".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;

    let adopted_status = parent
        .thread
        .session
        .services
        .local_agent_runtime
        .control(parent.thread.session.session_id())
        .ensure_v1_completion_watcher(
            Arc::clone(&child.thread),
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::response_observation::ResponseObservationPolicy::from_parts(
                /*commentary*/ false,
                crate::agent::response_observation::FinalResponseObservation::Wake,
            ),
            AgentStatus::Running,
        )
        .await
        .expect("adopt completed child");
    assert_eq!(
        adopted_status,
        AgentStatus::Completed(Some("completed during adoption".to_string()))
    );

    timeout(Duration::from_secs(5), async {
        loop {
            if subagent_notification_texts(parent.thread.session.as_ref())
                .await
                .len()
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("racing terminal should reach adopting parent");
    assert_eq!(
        subagent_notification_texts(parent.thread.session.as_ref()).await,
        vec![format_subagent_notification_message(
            AgentContextIdentity::Canonical {
                agent_id: child.thread_id,
            },
            &AgentStatus::Completed(Some("completed during adoption".to_string())),
        )]
    );
}

#[tokio::test]
async fn live_adoption_publishes_presentation_only_terminal_that_raced_running_status() {
    let (_, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let child = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start child thread");
    let child_turn = child.thread.session.new_default_turn().await;
    publish_agent_turn_started(child.thread.as_ref(), child_turn.as_ref()).await;
    child
        .thread
        .session
        .send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                root_turn_id: Some(child_turn.root_turn_id()),
                started_at: None,
                last_agent_message: Some("completed during presentation-only adoption".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;

    let adopted_status = parent
        .thread
        .session
        .services
        .local_agent_runtime
        .control(parent.thread.session.session_id())
        .ensure_v1_completion_watcher(
            Arc::clone(&child.thread),
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::response_observation::ResponseObservationPolicy::from_parts(
                /*commentary*/ false,
                crate::agent::response_observation::FinalResponseObservation::PresentationOnly,
            ),
            AgentStatus::Running,
        )
        .await
        .expect("adopt completed child for presentation-only delivery");
    assert_eq!(
        adopted_status,
        AgentStatus::Completed(Some(
            "completed during presentation-only adoption".to_string()
        ))
    );

    let completion_visibility = timeout(Duration::from_secs(5), async {
        loop {
            let event = parent
                .thread
                .next_event()
                .await
                .expect("parent completion event");
            let EventMsg::ItemCompleted(event) = event.msg else {
                continue;
            };
            let TurnItem::AgentMessage(item) = event.item else {
                continue;
            };
            if let Some(visibility) =
                sub_agent_completion_model_visibility_from_response_item_id(&item.id)
            {
                break visibility;
            }
        }
    })
    .await
    .expect("presentation-only completion should reach the adopting parent");
    assert_eq!(
        completion_visibility,
        SubAgentCompletionModelVisibility::NotVisible
    );
    assert_eq!(
        subagent_notification_texts(parent.thread.session.as_ref()).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn live_adoption_synthesizes_terminal_from_final_snapshot_status() {
    let (_, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let child = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start child thread");
    let child_turn = child.thread.session.new_default_turn().await;
    publish_agent_turn_started(child.thread.as_ref(), child_turn.as_ref()).await;
    child
        .thread
        .session
        .send_event(child_turn.as_ref(), EventMsg::ShutdownComplete)
        .await;

    let adopted_status = parent
        .thread
        .session
        .services
        .local_agent_runtime
        .control(parent.thread.session.session_id())
        .ensure_v1_completion_watcher(
            Arc::clone(&child.thread),
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::response_observation::ResponseObservationPolicy::from_parts(
                /*commentary*/ false,
                crate::agent::response_observation::FinalResponseObservation::Wake,
            ),
            AgentStatus::Running,
        )
        .await
        .expect("adopt shutdown child");
    assert_eq!(adopted_status, AgentStatus::Shutdown);

    timeout(Duration::from_secs(5), async {
        loop {
            if subagent_notification_texts(parent.thread.session.as_ref())
                .await
                .len()
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("synthetic terminal should reach adopting parent");
    assert_eq!(
        subagent_notification_texts(parent.thread.session.as_ref()).await,
        vec![format_subagent_notification_message(
            AgentContextIdentity::Canonical {
                agent_id: child.thread_id,
            },
            &AgentStatus::Shutdown,
        )]
    );
}

#[tokio::test]
async fn resume_agent_x_returns_status_and_persists_audit_without_subscribing() {
    let manager = thread_manager();
    let (_, turn) = make_session_and_context().await;
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent thread");
    let child_id = spawn_idle_v1_child(&parent.thread, config).await;
    let child = manager
        .get_thread(child_id)
        .await
        .expect("owned idle target");
    let session = Arc::clone(&parent.thread.session);
    let turn = session.new_default_turn().await;

    let output = ResumeAgentHandler
        .handle(invocation(
            Arc::clone(&session),
            turn,
            "resume_agent",
            function_payload(json!({
                "id": child_id.to_string(),
                "w": "x",
            })),
        ))
        .await
        .expect("resume_agent x should return the live target status");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("resume_agent result should be json");

    assert_eq!(result["status"], json!("idle"));
    assert_eq!(success, Some(true));
    assert!(
        session
            .services
            .local_agent_runtime
            .control(session.session_id())
            .response_observation_snapshots(
                session.presentation_id(),
                child.session.presentation_id(),
            )
            .is_empty(),
        "x must not create a runtime response watcher relationship"
    );
    parent
        .thread
        .flush_rollout()
        .await
        .expect("flush parent audit record");
    let stored = parent
        .thread
        .session
        .services
        .thread_store
        .load_canonical_artifact_segments(codex_thread_store::LoadThreadHistoryParams {
            thread_id: parent.thread_id,
            include_archived: true,
        })
        .await
        .expect("read complete parent audit");
    assert_eq!(
        stored.segments.len(),
        1,
        "the parent has no inherited lineage"
    );
    let observations = stored
        .segments
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            RolloutItem::AgentResponseObservation(observation)
                if observation.target_thread_id == child_id =>
            {
                Some(observation)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        observations.len(),
        2,
        "idle spawn and resume are both audited"
    );
    let observation = observations.last().expect("resolved x audit observation");
    assert_eq!(
        (
            observation.observer_thread_id,
            observation.target_thread_id,
            observation.pending_commentary,
            observation.final_delivery,
        ),
        (
            parent.thread_id,
            child_id,
            false,
            codex_protocol::protocol::AgentResponseFinalDelivery::None,
        )
    );
}

#[tokio::test]
async fn resume_agent_rejects_when_depth_limit_exceeded() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let control = manager
        .agent_control()
        .with_session_id(session.session_id(), usize::MAX);
    set_agent_control(&mut session, control);

    let max_depth = turn.config.agent_max_depth;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: max_depth,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": ThreadId::new().to_string()})),
    );
    let Err(err) = ResumeAgentHandler.handle(invocation).await else {
        panic!("resume should fail when depth limit exceeded");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Agent depth limit reached. Solve the task yourself.".to_string()
        )
    );
}

#[tokio::test]
async fn wait_agent_rejects_non_positive_timeout() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "targets": [ThreadId::new().to_string()],
            "timeout_ms": 0
        })),
    );
    let Err(err) = WaitAgentHandler::default().handle(invocation).await else {
        panic!("non-positive timeout should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("timeout_ms must be greater than zero".to_string())
    );
}

#[tokio::test]
async fn wait_agent_rejects_invalid_target() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({"targets": ["id:invalid"]})),
    );
    let Err(err) = WaitAgentHandler::default().handle(invocation).await else {
        panic!("invalid id should be rejected");
    };
    let FunctionCallError::RespondToModel(msg) = err else {
        panic!("expected respond-to-model error");
    };
    assert!(msg.starts_with("invalid agent UUID \"invalid\":"));
}

#[tokio::test]
async fn wait_agent_rejects_empty_targets() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({"targets": []})),
    );
    let Err(err) = WaitAgentHandler::default().handle(invocation).await else {
        panic!("empty ids should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("agent targets must be non-empty".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_accepts_timeout_only_argument() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");

    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "hello from worker".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = wait_task
        .await
        .expect("wait task should join")
        .expect("timeout-only args should be accepted in v2 mode");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_cancelled_wait_releases_terminal_presentation() {
    let (_session, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let manager = thread_manager();
    let parent = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start live wait parent");
    let session = Arc::clone(&parent.thread.session);
    let turn = session.new_default_turn().await;
    let child =
        crate::agent::control::SessionPresentationId::new(ThreadId::new(), uuid::Uuid::now_v7());
    let _registration = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .register_completion_watcher_with_parent(child, &parent.thread, "/root/worker")
        .expect("register exact live parent");
    let wait_task = tokio::spawn({
        let session = Arc::clone(&session);
        let turn = Arc::clone(&turn);
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    timeout(Duration::from_secs(1), async {
        loop {
            let event = parent.thread.next_event().await.expect("wait start event");
            if matches!(
                event.msg,
                EventMsg::ItemStarted(ref event)
                    if matches!(
                        event.item,
                        TurnItem::CollabAgentToolCall(ref item)
                            if item.tool == CollabAgentTool::Wait
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("wait handler should register and emit its start item");
    let presentation = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .record_agent_terminal_presentation(
            session.presentation_id(),
            child,
            "child-turn",
            AgentStatus::Completed(Some("done".to_string())).into(),
            crate::agent::control::TerminalPresentationDelivery::Direct,
            || {},
        )
        .expect("direct terminal presentation");
    assert!(
        timeout(
            Duration::from_millis(20),
            presentation.wait_owns_presentation()
        )
        .await
        .is_err(),
        "active wait should hold terminal presentation ownership open"
    );

    wait_task.abort();
    let wait_error = match wait_task.await {
        Ok(_) => panic!("wait task should be cancelled"),
        Err(err) => err,
    };
    assert!(wait_error.is_cancelled());
    assert!(!presentation.wait_owns_presentation().await);
    drop(presentation.take_accepted_completion_delivery());
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("shutdown wait parent");
}

#[tokio::test]
async fn multi_agent_v2_wait_commits_when_completed_item_is_delivered() {
    let (_session, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let manager = thread_manager();
    let parent = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start live wait parent");
    let session = Arc::clone(&parent.thread.session);
    let turn = session.new_default_turn().await;
    let child_thread_id = ThreadId::new();
    let child =
        crate::agent::control::SessionPresentationId::new(child_thread_id, uuid::Uuid::now_v7());
    let _registration = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .register_completion_watcher_with_parent(child, &parent.thread, "/root/worker")
        .expect("register exact live parent");
    let wait_task = tokio::spawn({
        let session = Arc::clone(&session);
        let turn = Arc::clone(&turn);
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    timeout(Duration::from_secs(1), async {
        loop {
            let event = parent.thread.next_event().await.expect("wait start event");
            if matches!(
                event.msg,
                EventMsg::ItemStarted(ref event)
                    if matches!(
                        event.item,
                        TurnItem::CollabAgentToolCall(ref item)
                            if item.tool == CollabAgentTool::Wait
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("wait handler should register and emit its start item");
    let presentation = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .record_agent_terminal_presentation(
            session.presentation_id(),
            child,
            "child-turn",
            AgentStatus::Completed(Some("done".to_string())).into(),
            crate::agent::control::TerminalPresentationDelivery::Direct,
            || {},
        )
        .expect("direct terminal presentation");
    let mut communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("agent path"),
        AgentPath::root(),
        Vec::new(),
        "done".to_string(),
        /*trigger_turn*/ false,
    );
    communication.id = Some(presentation.completion_context_response_item_id());
    let accepted = presentation
        .take_accepted_completion_delivery()
        .expect("the exact parent accepted this terminal completion");
    let response = communication.to_model_input_item();
    assert_eq!(
        session
            .persist_completion_context(
                response.clone(),
                &accepted,
                crate::session::CompletionContextDelivery::QueueOnly,
            )
            .await
            .expect("acknowledged canonical completion context"),
        crate::session::CompletionContextPublication::Published,
    );
    assert!(
        !session
            .clone_history()
            .await
            .raw_items()
            .any(|item| item == &response),
        "queue acceptance must not install model context before consumption"
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.into(), TurnStartOptions::default())
        .await;

    timeout(Duration::from_secs(1), async {
        loop {
            let event = parent
                .thread
                .next_event()
                .await
                .expect("wait completion event");
            if matches!(
                event.msg,
                EventMsg::ItemCompleted(ref event)
                    if matches!(
                        event.item,
                        TurnItem::CollabAgentToolCall(ref item)
                            if item.tool == CollabAgentTool::Wait
                                && item.agents_states.contains_key(&child_thread_id)
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("wait handler should deliver its populated completion item");

    assert!(presentation.wait_owns_presentation().await);
    wait_task
        .await
        .expect("wait task should join")
        .expect("wait handler should succeed");
    drop(accepted);
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("shutdown wait parent");
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_clamps_timeout_below_configured_min() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 50;
    config.multi_agent_v2.max_wait_timeout_ms = 1_000;
    config.multi_agent_v2.default_wait_timeout_ms = 50;
    set_turn_config(&mut turn, config);

    tokio::time::pause();
    let started_at = tokio::time::Instant::now();
    let output = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 1})),
        ))
        .await
        .expect("wait_agent should succeed");
    let elapsed = started_at.elapsed();
    tokio::time::resume();

    assert!(
        elapsed >= Duration::from_millis(/*millis*/ 50)
            && elapsed <= Duration::from_millis(/*millis*/ 51),
        "wait_agent should time out at the configured minimum: {elapsed:?}"
    );
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message:
                "Wait timed out.\n\nRequested timeout of 1ms was clamped to the minimum of 50ms."
                    .to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_accepts_explicit_timeout_at_configured_min() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 1_000;
    config.multi_agent_v2.default_wait_timeout_ms = 50;
    set_turn_config(&mut turn, config);

    let output = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 1})),
        ))
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_uses_configured_default_timeout() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 1_000;
    config.multi_agent_v2.default_wait_timeout_ms = 50;
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let early = timeout(
        Duration::from_millis(/*millis*/ 20),
        WaitAgentHandlerV2::default().handle(invocation(
            session.clone(),
            turn.clone(),
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await;
    assert!(
        early.is_err(),
        "wait_agent should not return before the configured default timeout"
    );

    let output = timeout(
        Duration::from_secs(/*secs*/ 1),
        WaitAgentHandlerV2::default().handle(invocation(
            session,
            turn,
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await
    .expect("configured default should be shorter than the test timeout")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_allows_zero_configured_timeout() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 0;
    config.multi_agent_v2.max_wait_timeout_ms = 0;
    config.multi_agent_v2.default_wait_timeout_ms = 0;
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let output = timeout(
        Duration::from_secs(/*secs*/ 1),
        WaitAgentHandlerV2::default().handle(invocation(
            session,
            turn,
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await
    .expect("zero timeout should complete immediately")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_rejects_timeout_above_configured_max() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 50;
    config.multi_agent_v2.default_wait_timeout_ms = 1;
    set_turn_config(&mut turn, config);

    let Err(err) = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 500})),
        ))
        .await
    else {
        panic!("timeout above configured maximum should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("timeout_ms must be at most 50".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_accepts_explicit_timeout_at_configured_max() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 1;
    config.multi_agent_v2.default_wait_timeout_ms = 1;
    set_turn_config(&mut turn, config);

    let output = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 1})),
        ))
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn wait_agent_hides_foreign_targets_from_events() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    let mut session = Arc::into_inner(session).expect("test session");
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let owner = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start owning root");
    let owned = spawn_idle_v1_child(&owner.thread, config.clone()).await;
    let foreign = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("start foreign root");
    bind_session_to_thread(&mut session, &owner.thread);
    let invocation = invocation(
        Arc::new(session),
        turn,
        "wait_agent",
        function_payload(json!({
            "targets": [owned, foreign.thread_id],
            "timeout_ms": 10_000
        })),
    );
    let error = WaitAgentHandler::default()
        .handle(invocation)
        .await
        .err()
        .expect("a mixed wait cannot observe a foreign UUID");
    assert_eq!(
        error,
        FunctionCallError::RespondToModel(format!(
            "agent {} is not controlled by this root; use resume_agent to adopt it",
            foreign.thread_id
        ))
    );
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|event| match event.msg {
            EventMsg::ItemStarted(event) => matches!(event.item, TurnItem::CollabAgentToolCall(_)),
            EventMsg::ItemCompleted(event) =>
                matches!(event.item, TurnItem::CollabAgentToolCall(_)),
            _ => false,
        }),
        "a denied wait must not publish target state"
    );
}

#[tokio::test]
async fn wait_agent_times_out_when_status_is_not_final() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start owning parent");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let thread = manager.get_thread(agent_id).await.expect("owned child");
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "wait_agent",
        function_payload(json!({
            "targets": [agent_id.to_string()],
            "timeout_ms": MIN_WAIT_TIMEOUT_MS
        })),
    );
    let output = WaitAgentHandler::default()
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::new(),
            timed_out: true,
            return_reason: wait::WaitReturnReason::Timeout,
            mail_only_targets: Vec::new(),
        }
    );
    assert_eq!(success, None);

    thread.shutdown_and_wait().await.expect("stop owned child");
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("stop parent");
}

#[tokio::test]
async fn wait_agent_clamps_short_timeouts_to_minimum() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start owning parent");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let thread = manager.get_thread(agent_id).await.expect("owned child");
    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "wait_agent",
        function_payload(json!({
            "targets": [agent_id.to_string()],
            "timeout_ms": 10
        })),
    );

    let early = timeout(
        Duration::from_millis(50),
        WaitAgentHandler::default().handle(invocation),
    )
    .await;
    assert!(
        early.is_err(),
        "wait_agent should not return before the minimum timeout clamp"
    );

    thread.shutdown_and_wait().await.expect("stop owned child");
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("stop parent");
}

#[tokio::test]
async fn wait_agent_returns_final_status_without_timeout() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start owning parent");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let thread = manager.get_thread(agent_id).await.expect("owned child");
    let mut status_rx = thread.subscribe_status();

    let _ = thread
        .submit(Op::Shutdown)
        .await
        .expect("shutdown should submit");
    let _ = timeout(Duration::from_secs(1), status_rx.changed())
        .await
        .expect("shutdown status should arrive");

    let invocation = invocation(
        Arc::clone(&parent.thread.session),
        parent.thread.session.new_default_turn().await,
        "wait_agent",
        function_payload(json!({
            "targets": [agent_id.to_string()],
            "timeout_ms": 10_000
        })),
    );
    let output = WaitAgentHandler::default()
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::from([(agent_id.to_string(), AgentStatus::Shutdown)]),
            timed_out: false,
            return_reason: wait::WaitReturnReason::Completion,
            mail_only_targets: Vec::new(),
        }
    );
    assert_eq!(success, None);
    thread.shutdown_and_wait().await.expect("join owned child");
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("stop parent");
}

#[tokio::test]
async fn wait_agent_preserves_terminal_status_across_immediate_next_turn() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start owning parent");
    let child_thread_id = spawn_idle_v1_child(&parent.thread, config).await;
    let child = manager
        .get_thread(child_thread_id)
        .await
        .expect("owned child");
    let session = Arc::clone(&parent.thread.session);
    let turn = session.new_default_turn().await;
    let wait_task = tokio::spawn({
        let session = Arc::clone(&session);
        let turn = Arc::clone(&turn);
        async move {
            WaitAgentHandler::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({
                        "targets": [child_thread_id.to_string()],
                        "timeout_ms": 10_000
                    })),
                ))
                .await
        }
    });
    timeout(Duration::from_secs(1), async {
        loop {
            let event = parent.thread.next_event().await.expect("wait start event");
            if matches!(
                event.msg,
                EventMsg::ItemStarted(ref event)
                    if matches!(
                        event.item,
                        TurnItem::CollabAgentToolCall(ref item)
                            if item.tool == CollabAgentTool::Wait
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("wait handler should subscribe before emitting its start item");

    let child_turn = child.session.new_history_only_turn().await;
    publish_agent_turn_started(child.as_ref(), child_turn.as_ref()).await;
    child
        .session
        .send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: child_turn.turn_metadata_state.root_turn_id(),
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("child done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    let next_child_turn = child.session.new_history_only_turn().await;
    publish_agent_turn_started(child.as_ref(), next_child_turn.as_ref()).await;
    let output = timeout(Duration::from_secs(1), wait_task)
        .await
        .expect("wait should observe the lossless terminal transition")
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::from([(
                child_thread_id.to_string(),
                AgentStatus::Completed(Some("child done".to_string())),
            )]),
            timed_out: false,
            return_reason: wait::WaitReturnReason::Completion,
            mail_only_targets: Vec::new(),
        }
    );
    assert_eq!(success, None);
    child.shutdown_and_wait().await.expect("stop owned child");
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("stop parent");
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_returns_summary_for_mailbox_activity() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "test_process"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "test_process")
        .await
        .expect("relative path should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");
    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "completed".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let wait_output = wait_task
        .await
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(wait_output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_returns_for_already_queued_mail() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "already queued".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = timeout(
        Duration::from_millis(500),
        WaitAgentHandlerV2::default().handle(invocation(
            session,
            turn,
            "wait_agent",
            function_payload(json!({"timeout_ms": 10_000})),
        )),
    )
    .await
    .expect("already queued mail should complete wait_agent immediately")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_wakes_on_any_mailbox_notification() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    for task_name in ["worker_a", "worker_b"] {
        SpawnAgentHandlerV2::default()
            .handle(invocation(
                session.clone(),
                turn.clone(),
                "spawn_agent",
                function_payload(json!({
                    "message": format!("boot {task_name}"),
                    "task_message": format!("boot {task_name}"),
                    "task_name": task_name
                })),
            ))
            .await
            .expect("spawn worker");
    }
    let worker_b_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker_b")
        .await
        .expect("worker_b should resolve");
    let worker_b_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(worker_b_id)
        .expect("worker_b metadata")
        .agent_path
        .expect("worker_b path");

    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_b_path,
                AgentPath::root(),
                Vec::new(),
                "from worker b".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = wait_task
        .await
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_does_not_return_completed_content() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");
    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "sensitive child output".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = wait_task
        .await
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert!(!content.contains("sensitive child output"));
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_accepts_task_name_target() {
    let (_, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config.features.enable(Feature::MultiAgentV2).unwrap();
    config.apps_mcp_product_sku = Some("codex".into());
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("root thread should start");
    let session = root.thread.session.clone();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "core", "1", Default::default()).with_runtime_reader(),
    )
    .unwrap();
    let attach_metrics = |mut turn: Arc<TurnContext>| {
        let context = Arc::get_mut(&mut turn).unwrap();
        context.session_telemetry = context
            .session_telemetry
            .clone()
            .with_metrics(metrics.clone());
        turn
    };
    let turn = attach_metrics(session.new_default_turn().await);
    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let worker_thread = manager
        .get_thread(agent_id)
        .await
        .expect("worker thread should be resident");
    let worker_session = worker_thread.session.clone();
    let worker_turn = attach_metrics(worker_session.new_default_turn().await);
    SpawnAgentHandlerV2::default()
        .handle(invocation(
            worker_session.clone(),
            worker_turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect a child task",
                "task_message": "inspect a child task",
                "task_name": "child"
            })),
        ))
        .await
        .expect("child spawn should succeed");
    let child_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker/child")
        .await
        .expect("child path should resolve");

    let output = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "worker"})),
        ))
        .await
        .expect("interrupt_agent should succeed for v2 task names");
    let (content, success) = expect_text_output(output);
    let result: InterruptAgentResult =
        serde_json::from_str(&content).expect("interrupt_agent result should be json");
    assert_ne!(result.previous_status, AgentStatus::NotFound);
    assert_eq!(success, Some(true));
    assert_eq!(
        session
            .services
            .local_agent_runtime
            .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
            .await
            .expect("worker path should remain resolvable"),
        agent_id
    );
    manager
        .get_thread(agent_id)
        .await
        .expect("worker should remain resident");
    manager
        .get_thread(child_id)
        .await
        .expect("child should remain resident");
    let ops = manager.captured_ops();
    assert!(
        ops.iter()
            .any(|(thread_id, op)| *thread_id == agent_id && matches!(op, Op::InterruptAgent))
    );
    assert!(!ops.iter().any(|(thread_id, op)| {
        (*thread_id == agent_id || *thread_id == child_id) && matches!(op, Op::Shutdown)
    }));
    assert!(
        !ops.iter()
            .any(|(thread_id, op)| *thread_id == child_id && matches!(op, Op::InterruptAgent))
    );

    InterruptAgentHandler
        .handle(invocation(
            worker_session,
            worker_turn,
            "interrupt_agent",
            function_payload(json!({"target": child_id.to_string()})),
        ))
        .await
        .unwrap();
    assert!(
        InterruptAgentHandler
            .handle(invocation(
                session.clone(),
                turn.clone(),
                "interrupt_agent",
                function_payload(json!({"target": "/root"}))
            ))
            .await
            .is_err()
    );
    CloseAgentHandler
        .handle(invocation(
            session,
            turn,
            "close_agent",
            function_payload(json!({"target": child_id.to_string()})),
        ))
        .await
        .unwrap();

    let snapshot = metrics.snapshot().unwrap();
    let observations = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics);
    let mut counts = BTreeMap::new();
    for metric in observations.filter(|m| {
        matches!(
            m.name(),
            codex_otel::MULTI_AGENT_SPAWNED_METRIC | codex_otel::MULTI_AGENT_STOP_ACCEPTED_METRIC
        )
    }) {
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("subagent lifecycle metric should be a counter");
        };
        for point in sum.data_points() {
            let label = |key| {
                point
                    .attributes()
                    .find(|a| a.key.as_str() == key)
                    .map(|a| a.value.as_str().into_owned())
                    .unwrap_or_default()
            };
            assert_eq!(label("product_sku"), "codex");
            *counts
                .entry((metric.name().to_string(), label("caller"), label("action")))
                .or_insert(0) += point.value();
        }
    }
    let stop = codex_otel::MULTI_AGENT_STOP_ACCEPTED_METRIC;
    assert_eq!(
        counts,
        BTreeMap::from([
            (
                (
                    codex_otel::MULTI_AGENT_SPAWNED_METRIC.into(),
                    String::new(),
                    String::new()
                ),
                2
            ),
            ((stop.into(), "root".into(), "interrupt".into()), 1),
            ((stop.into(), "root".into(), "close".into()), 1),
            ((stop.into(), "subagent".into(), "interrupt".into()), 1),
        ])
    );
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_accepts_unloaded_task_name_target() {
    let codex_home = tempfile::tempdir().expect("create codex home");
    let (session, turn, _) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        codex_home.path(),
        |_config| {},
    )
    .await;
    let mut session = Arc::into_inner(session).expect("unshared test session");
    let mut turn = Arc::into_inner(turn).expect("unshared test turn");
    let mut config = (*turn.config).clone();
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("test config should allow sqlite");
    let state_db = init_state_db(&config)
        .await
        .expect("sqlite state db should initialize");
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        Some(state_db.clone()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    set_turn_config(&mut turn, config.clone());

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let stale_thread = manager
        .remove_thread(&agent_id)
        .await
        .expect("worker thread should be loaded before removal");
    stale_thread
        .submit(Op::Shutdown)
        .await
        .expect("removed worker thread should still accept shutdown");
    stale_thread.wait_until_terminated().await;

    let output = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "worker"})),
        ))
        .await
        .expect("interrupt_agent should accept unloaded v2 task names");
    let (content, success) = expect_text_output(output);
    let result: InterruptAgentResult =
        serde_json::from_str(&content).expect("interrupt_agent result should be json");
    assert_eq!(result.previous_status, AgentStatus::NotFound);
    assert_eq!(success, Some(true));

    let open_children = state_db
        .list_thread_spawn_children_with_status(
            root.thread_id,
            DirectionalThreadSpawnEdgeStatus::Open,
        )
        .await
        .expect("open children should load");
    assert_eq!(open_children, vec![agent_id]);
    let closed_children = state_db
        .list_thread_spawn_children_with_status(
            root.thread_id,
            DirectionalThreadSpawnEdgeStatus::Closed,
        )
        .await
        .expect("closed children should load");
    assert_eq!(closed_children, Vec::<ThreadId>::new());

    let output = ListAgentsHandlerV2
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].agent_name, "/root");
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_rejects_root_target_and_id() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let root_path_error = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "/root"})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject the root path");
    assert_eq!(
        root_path_error,
        FunctionCallError::RespondToModel("root is not a spawned agent".to_string())
    );

    let root_id_error = InterruptAgentHandler
        .handle(invocation(
            session,
            turn,
            "interrupt_agent",
            function_payload(json!({"target": root.thread_id.to_string()})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject the root thread id");
    assert_eq!(
        root_id_error,
        FunctionCallError::RespondToModel("root is not a spawned agent".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_rejects_self_target_by_id() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path),
        agent_nickname: None,
        agent_role: None,
    });

    let err = InterruptAgentHandler
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "interrupt_agent",
            function_payload(json!({"target": child_thread_id.to_string()})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject self-target by id");
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed"
                .to_string()
        )
    );
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_rejects_self_target_by_task_name() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path.clone()),
        agent_nickname: None,
        agent_role: None,
    });

    let err = InterruptAgentHandler
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "interrupt_agent",
            function_payload(json!({"target": child_path.to_string()})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject self-target by task name");
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed"
                .to_string()
        )
    );
}

#[tokio::test]
async fn close_agent_submits_shutdown_and_returns_previous_status() {
    let (_session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start parent");
    let agent_id = spawn_idle_v1_child(&parent.thread, config).await;
    let session = Arc::clone(&parent.thread.session);
    let turn = session.new_default_turn().await;
    let status_before = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .get_status(agent_id)
        .await;

    let invocation = invocation(
        session,
        turn,
        "close_agent",
        function_payload(json!({"target": agent_id.to_string()})),
    );
    let output = CloseAgentHandler
        .handle(invocation)
        .await
        .expect("close_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: close_agent::CloseAgentResult =
        serde_json::from_str(&content).expect("close_agent result should be json");
    assert_eq!(result.previous_status, status_before);
    assert_eq!(
        result.response_delivery,
        crate::agent::control::CloseAgentResponseDisposition::NotApplicable
    );
    assert_eq!(success, Some(true));

    let ops = manager.captured_ops();
    let submitted_shutdown = ops
        .iter()
        .any(|(id, op)| *id == agent_id && matches!(op, Op::Shutdown));
    assert_eq!(submitted_shutdown, true);

    let status_after = manager.agent_control().get_status(agent_id).await;
    assert_eq!(status_after, AgentStatus::NotFound);
    parent
        .thread
        .shutdown_and_wait()
        .await
        .expect("stop parent");
}

#[tokio::test]
async fn tool_handlers_cascade_close_and_resume_and_keep_explicitly_closed_subtrees_closed() {
    let codex_home = tempfile::tempdir().expect("create codex home");
    let (_session, turn, _) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        codex_home.path(),
        |_config| {},
    )
    .await;
    let mut config = turn.config.as_ref().clone();
    config.agent_max_depth = 3;
    config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("test config should allow workspace writes");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("test config should allow sqlite");
    let state_db = init_state_db(&config).await;
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy"));
    let manager = ThreadManager::new(
        &config,
        crate::build_startup_models(
            &config,
            auth_manager.clone(),
            "11111111-1111-4111-8111-111111111111".to_string(),
            Arc::new(ModelCatalogSettings::disk(config.codex_home.to_path_buf())),
        ),
        crate::CodexAppsToolsCache::default(),
        SessionSource::Exec,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        empty_extension_registry(),
        Arc::new(crate::test_support::EmptyUserInstructionsProvider),
        /*analytics_events_client*/ None,
        crate::thread_manager::passthrough_image_store(),
        ThreadStoreBuilder::from_config(&config, state_db.clone()).build(),
        local_agent_graph_store_from_state_db(state_db.as_ref()),
        /*attestation_provider*/ None,
        /*external_time_provider*/ None,
    );

    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("parent thread should start");
    let parent_thread_id = parent.thread_id;
    let parent_session = parent.thread.session.clone();
    let parent_turn = parent_session.new_default_turn().await;
    let mut owner_config = parent_turn
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("parent should have an environment")
        .config()
        .clone();
    let owner_permission_profile = PermissionProfile::read_only();
    owner_config.permission_profile =
        PermissionProfileSnapshot::legacy(owner_permission_profile.clone());
    let parent_environment = parent.thread.environment_selections().await.remove(0);
    parent
        .thread
        .environment_ready(&parent_environment, owner_config)
        .await
        .expect("owner environment should be installed");

    let child_turn = parent_session.new_default_turn().await;
    let child_spawn_output = SpawnAgentHandler::default()
        .handle(invocation(
            parent_session.clone(),
            child_turn,
            "spawn_agent",
            function_payload(json!({"message": "hello child"})),
        ))
        .await
        .expect("child spawn should succeed");
    let (child_content, child_success) = expect_text_output(child_spawn_output);
    let child_result: serde_json::Value =
        serde_json::from_str(&child_content).expect("child spawn result should be json");
    let child_thread_id = parse_agent_id(
        child_result
            .get("agent_id")
            .and_then(serde_json::Value::as_str)
            .expect("child spawn result should include agent_id"),
    );
    assert_eq!(child_success, Some(true));

    let child_thread = manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let child_session = child_thread.session.clone();
    let grandchild_spawn_output = SpawnAgentHandler::default()
        .handle(invocation(
            child_session.clone(),
            child_session.new_default_turn().await,
            "spawn_agent",
            function_payload(json!({"message": "hello grandchild"})),
        ))
        .await
        .expect("grandchild spawn should succeed");
    let (grandchild_content, grandchild_success) = expect_text_output(grandchild_spawn_output);
    let grandchild_result: serde_json::Value =
        serde_json::from_str(&grandchild_content).expect("grandchild spawn result should be json");
    let grandchild_thread_id = parse_agent_id(
        grandchild_result
            .get("agent_id")
            .and_then(serde_json::Value::as_str)
            .expect("grandchild spawn result should include agent_id"),
    );
    assert_eq!(grandchild_success, Some(true));

    let close_output = CloseAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "close_agent",
            function_payload(json!({"target": child_thread_id.to_string()})),
        ))
        .await
        .expect("close_agent should close the child subtree");
    let (close_content, close_success) = expect_text_output(close_output);
    let close_result: close_agent::CloseAgentResult =
        serde_json::from_str(&close_content).expect("close_agent result should be json");
    assert_ne!(close_result.previous_status, AgentStatus::NotFound);
    assert_eq!(close_success, Some(true));
    assert_eq!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let child_resume_output = ResumeAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "resume_agent",
            function_payload(json!({"id": child_thread_id.to_string()})),
        ))
        .await
        .expect("resume_agent should reopen the child subtree");
    let (child_resume_content, child_resume_success) = expect_text_output(child_resume_output);
    let child_resume_result: serde_json::Value =
        serde_json::from_str(&child_resume_content).expect("resume result should be json");
    assert_ne!(child_resume_result["status"], json!("notFound"));
    assert_eq!(child_resume_success, Some(true));
    assert_ne!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .get_thread(child_thread_id)
            .await
            .expect("resumed child thread should exist")
            .config_snapshot()
            .await
            .permission_profile,
        owner_permission_profile
    );
    assert_ne!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let close_again_output = CloseAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "close_agent",
            function_payload(json!({"target": child_thread_id.to_string()})),
        ))
        .await
        .expect("close_agent should be repeatable for the child subtree");
    let (close_again_content, close_again_success) = expect_text_output(close_again_output);
    let close_again_result: close_agent::CloseAgentResult =
        serde_json::from_str(&close_again_content)
            .expect("second close_agent result should be json");
    assert_ne!(close_again_result.previous_status, AgentStatus::NotFound);
    assert_eq!(close_again_success, Some(true));
    assert_eq!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    parent.thread.ensure_rollout_materialized().await;
    let parent_rollout = parent.thread.rollout_path().expect("persisted parent");
    let _ = manager
        .agent_control()
        .shutdown_live_agent(parent_thread_id)
        .await
        .expect("parent shutdown should succeed");
    assert_eq!(
        manager.agent_control().get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );

    let resumed_parent = manager
        .resume_legacy_thread_from_rollout(
            config,
            parent_rollout,
            auth_manager,
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await
        .expect("user resume should reopen the parent thread");
    assert_eq!(resumed_parent.thread_id, parent_thread_id);
    assert_ne!(
        manager.agent_control().get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let shutdown_report = manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(shutdown_report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(shutdown_report.timed_out, Vec::<ThreadId>::new());
}

#[test_case::test_case(false; "inactive_parent")]
#[test_case::test_case(true; "active_parent")]
#[tokio::test]
async fn build_agent_spawn_config_uses_captured_step_settings_and_turn_context_values(
    parent_enabled: bool,
) {
    let (_session, mut turn) = make_session_and_context().await;
    update_turn_settings_for_test(&mut turn, |settings| {
        update_selected_settings_for_test(settings, |selected| {
            selected.collaboration_mode.settings.model = "stale-turn-model".to_string();
            selected.collaboration_mode.settings.reasoning_effort = Some(ReasoningEffort::Low);
            selected.service_tier = Some("default".to_string());
        });
        Arc::make_mut(&mut settings.model_info).slug = "stale-turn-model".to_string();
        settings.reasoning_summary = ReasoningSummary::Concise;
    });
    let base_instructions = BaseInstructions {
        text: "base".to_string(),
        provenance: Some(BaseInstructionsProvenance::Model {
            model: "captured-step-model".to_string(),
        }),
    };
    turn.developer_instructions = Some("dev".to_string());
    let mut config = (*turn.config).clone();
    config.compact_prompt = Some("compact".to_string());
    config.permissions.shell_environment_policy = ShellEnvironmentPolicy {
        use_profile: true,
        ..ShellEnvironmentPolicy::default()
    };
    config.codex_linux_sandbox_exe = Some(PathBuf::from("/bin/echo"));
    turn.config = Arc::new(config);
    let temp_dir = tempfile::tempdir().expect("temp dir");
    #[allow(deprecated)]
    {
        turn.cwd = temp_dir.abs();
    }
    #[allow(deprecated)]
    let turn_cwd = turn.cwd.clone();
    let base_profile = turn.config.permissions.effective_permission_profile();
    let permission_profile = [
        PermissionProfile::read_only(),
        PermissionProfile::workspace_write()
            .materialize_project_roots_with_workspace_roots(&[turn_cwd]),
        PermissionProfile::Disabled,
    ]
    .into_iter()
    .find(|candidate| {
        *candidate != base_profile
            && turn
                .config
                .permissions
                .can_set_permission_profile(candidate)
                .is_ok()
    })
    .unwrap_or(base_profile);
    turn.initial_environments.environments.clear();
    Arc::make_mut(&mut turn.config)
        .permissions
        .set_permission_profile(permission_profile)
        .expect("permission profile set");
    Arc::make_mut(&mut turn.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");

    let parent_config = Arc::make_mut(&mut turn.config);
    parent_config
        .prepare_token_budget_for_startup()
        .expect("capture configured token budget");
    parent_config
        .features
        .set_enabled(Feature::TokenBudget, parent_enabled)
        .expect("set parent experimental context");
    parent_config
        .token_budget
        .get_or_insert_default()
        .use_history_notes_extension = parent_enabled;
    let mut expected = parent_config.clone();
    turn.configured_token_budget = expected.token_budget.clone();
    Arc::make_mut(&mut turn.config)
        .token_budget
        .get_or_insert_default()
        .guidance_message = Some("Parent model's resolved guidance.".to_string());

    let mut step_context = StepContext::for_test(Arc::new(turn));
    let settings = Arc::make_mut(
        &mut Arc::get_mut(&mut step_context)
            .expect("step context should not be shared")
            .settings,
    );
    update_selected_settings_for_test(settings, |selected| {
        selected.collaboration_mode.settings.model = "captured-step-model".to_string();
        selected.collaboration_mode.settings.reasoning_effort = None;
        selected.service_tier = Some("priority".to_string());
    });
    let model_info = Arc::make_mut(&mut settings.model_info);
    model_info.slug = "captured-step-model".to_string();
    model_info.default_reasoning_level = Some(ReasoningEffort::High);
    settings.reasoning_summary = ReasoningSummary::Detailed;

    let turn = step_context.turn.as_ref();
    let config =
        build_agent_spawn_config(&base_instructions, step_context.as_ref()).expect("spawn config");
    expected.base_instructions_provenance = base_instructions.provenance.clone();
    expected.base_instructions = Some(base_instructions.text);
    expected.model = Some("captured-step-model".to_string());
    expected.model_provider = turn.provider.info().clone();
    expected.model_reasoning_effort = Some(ReasoningEffort::High);
    expected.model_reasoning_summary = Some(ReasoningSummary::Detailed);
    expected.developer_instructions = turn.developer_instructions.clone();
    #[allow(deprecated)]
    {
        expected.cwd = turn.cwd.clone();
    }
    expected
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");
    assert_eq!(config, expected);
}

#[tokio::test]
async fn child_agents_inherit_thread_routing_when_parent_overrides_it_for_one_turn() {
    let home = tempfile::tempdir().expect("create test home");
    let (session, _, _events) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("test"),
        Vec::new(),
        home.path(),
        |config| config.code_mode.direct_only_tool_namespaces = vec!["thread_tools".into()],
    )
    .await;
    let turn = session
        .new_turn_with_default_settings(
            "parent-turn".into(),
            crate::session::turn_context::NewTurnContextOptions {
                direct_only_tool_namespaces: Some(vec!["user_message".into()]),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        turn.config.code_mode.direct_only_tool_namespaces,
        ["user_message"]
    );
    let resumed = build_agent_resume_config(&turn).expect("resume config");
    let step = StepContext::for_test(turn);
    let spawned =
        build_agent_spawn_config(&BaseInstructions::default(), &step).expect("spawn config");
    for config in [spawned, resumed] {
        assert_eq!(
            config.code_mode.direct_only_tool_namespaces,
            ["thread_tools"]
        );
    }
}

#[tokio::test]
async fn build_agent_resume_config_clears_base_instructions() {
    let (_session, mut turn) = make_session_and_context().await;
    let mut base_config = (*turn.config).clone();
    base_config.base_instructions = Some("caller-base".to_string());
    base_config.base_instructions_provenance = Some(BaseInstructionsProvenance::Model {
        model: turn.model_info().slug.clone(),
    });
    turn.config = Arc::new(base_config);
    Arc::make_mut(&mut turn.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");
    let environment_permission_profile =
        if turn.permission_profile() == PermissionProfile::read_only() {
            PermissionProfile::workspace_write()
        } else {
            PermissionProfile::read_only()
        };
    let TurnEnvironmentState::Ready(environment) = turn
        .initial_environments
        .environments
        .first_mut()
        .expect("parent environment should exist")
    else {
        panic!("parent environment should be ready");
    };
    environment.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(environment_permission_profile);

    let config = build_agent_resume_config(&turn).expect("resume config");

    let mut expected = (*turn.config).clone();
    expected.base_instructions = None;
    expected.base_instructions_provenance = None;
    expected.model = Some(turn.model_info().slug.clone());
    expected.model_provider = turn.provider.info().clone();
    expected.model_reasoning_effort = turn.reasoning_effort().cloned();
    expected.model_reasoning_summary = Some(turn.reasoning_summary());
    expected.developer_instructions = turn.developer_instructions.clone();
    #[allow(deprecated)]
    {
        expected.cwd = turn.cwd.clone();
    }
    expected
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");
    assert_eq!(config, expected);
}

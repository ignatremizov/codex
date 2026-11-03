use super::*;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use crate::tools::handlers::McpHandler;
use crate::tools::registry::ToolExecutor;
use codex_features::Feature;
use codex_history::CodexHarnessMetadata;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::turn_input::TurnStartOptions;
use codex_user_input::ResolvedUserInput;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn inventory(server: &str, body: &str) -> ResponseItemEnvelope {
    ResponseItemEnvelope::new(ContextualUserFragment::into(McpServerUseInstructions::new(
        codex_mcp::McpServerKey::unscoped(server),
        body.to_string(),
    )))
}

#[tokio::test]
async fn inventory_retry_deduplication_preserves_a_later_reversion() {
    let (session, turn) = make_session_and_context().await;
    let first = inventory("docs", "first inventory");
    let second = inventory("docs", "second inventory");
    for item in [first.clone(), second.clone(), first.clone(), first.clone()] {
        session
            .record_mcp_use_items(turn.model_info(), vec![item])
            .await;
    }
    let expected = [(1, first.clone()), (2, second), (3, first)].map(|(sequence, mut envelope)| {
        envelope.metadata = Some(CodexHarnessMetadata {
            history_sequence: Some(sequence),
            sampled_through_sequence: Some(0),
            ..Default::default()
        });
        envelope
    });
    assert_eq!(session.clone_history().await.annotated_items(), &expected);
}

fn tool(server: &str, name: &str) -> ToolInfo {
    serde_json::from_value(json!({
        "server_name": server,
        "tool_name": name,
        "tool_namespace": format!("mcp__{server}"),
        "tool": {"name": name, "description": "complete schema", "inputSchema": {"type": "object"}},
        "connector_id": null,
        "connector_name": null
    }))
    .expect("tool fixture")
}

#[test]
fn first_advertisement_freezes_only_non_apps_direct_inventory() {
    let state = McpPromptState::new(HashMap::new());
    let direct = tool("docs", "read");
    let deferred = tool("other", "search");
    let app = tool(CODEX_APPS_MCP_SERVER_NAME, "app");
    let specs = [&direct, &app]
        .into_iter()
        .map(|tool| McpHandler::new(tool.clone()).expect("MCP handler").spec())
        .collect::<Vec<_>>();
    // Planning the actual declarations does not publish the session contract.
    assert_eq!(*state.direct_tools.lock().expect("prompt state"), None);
    let catalog = ResolvedMcpCatalog::default();
    state.freeze(&[direct.clone(), deferred, app], &specs, &catalog);
    state.freeze(&[tool("docs", "replacement")], &[], &catalog);
    assert_eq!(
        *state.direct_tools.lock().expect("prompt state"),
        Some(HashMap::from([(
            direct.canonical_tool_name().to_string(),
            FrozenMcpTool {
                tool: direct,
                requires_live_catalog: false,
            }
        )])),
    );
}

#[test]
fn explicit_inventory_preserves_full_text_and_server_identity() {
    let server = "docs ` </server_name_b64> with spaces";
    let body = serde_json::to_string_pretty(&json!({
        "schema": "complete-schema ".repeat(10_000)
    }))
    .expect("inventory JSON");
    let item = inventory(server, &body);
    let key = McpServerKey::unscoped(server);
    let text = use_text(&item.item, &key).expect("recognized inventory");
    assert!(text.contains(&body));
    assert_eq!(McpServerUseInstructions::parse_server(&text), Some(key));
    assert!(McpServerUseInstructions::matches_response_item(&item.item));
}

#[tokio::test]
async fn active_boundary_preserves_annotated_input_order_without_follow_up() {
    let option_fields = |options: TurnStartOptions| {
        (
            options.turn_trigger,
            options.final_output_json_schema,
            options.service_tier,
            options.parent_turn_id,
            options.root_turn_id,
            options.cyber_access_program,
        )
    };
    let (session, _) = make_session_and_context().await;
    let session = Arc::new(session);
    let active = ActiveTurn::default();
    let state = Arc::clone(&active.turn_state);
    *session.active_turn.lock().await = Some(active);
    let before = TurnInput::UserInput {
        content: vec![ResolvedUserInput::text("before".to_string())],
        client_id: None,
        metadata: super::super::UserInputMetadata {
            acceptance_order: Some(7),
            ..Default::default()
        },
    };
    let mut explicit = inventory("docs", "[]");
    explicit.metadata = Some(CodexHarnessMetadata {
        client_authored: true,
        ..Default::default()
    });
    let after = TurnInput::FunctionCallOutput(ResponseItemEnvelope {
        item: ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some("call".to_string()),
            name: None,
            namespace: None,
            output: codex_protocol::models::FunctionCallOutputPayload::from_text(
                "result".to_string(),
            ),
            internal_chat_message_metadata_passthrough: None,
        },
        metadata: Some(CodexHarnessMetadata {
            user_input_order: Some(9),
            ..Default::default()
        }),
    });
    session
        .input_queue
        .extend_pending_input_for_turn_state(
            &state,
            vec![
                before.clone(),
                TurnInput::ResponseItem(explicit.clone()),
                after.clone(),
            ],
        )
        .await;
    let mail = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::root(),
        Vec::new(),
        "following mail".to_string(),
        /*trigger_turn*/ true,
    );
    let mail_options = TurnStartOptions {
        turn_trigger: Some("following-mail".to_string()),
        final_output_json_schema: Some(json!({"type": "object"})),
        service_tier: Some("priority".to_string()),
        parent_turn_id: Some("parent-turn".to_string()),
        root_turn_id: Some("root-turn".to_string()),
        ..Default::default()
    };
    session
        .input_queue
        .enqueue_mailbox_communication(mail.clone().into(), mail_options.clone())
        .await;
    let (accepted, options) = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await;
    assert_eq!(
        (accepted, option_fields(options)),
        (
            vec![before.into()],
            option_fields(TurnStartOptions::default())
        )
    );
    assert!(
        !session
            .input_queue
            .has_pending_input(&session.active_turn)
            .await
    );
    assert_eq!(
        session
            .input_queue
            .take_pending_input_for_turn_state(&state)
            .await,
        vec![TurnInput::ResponseItem(explicit).into(), after.into()],
    );
    let (mailbox, options) = session.input_queue.drain_mailbox_input_items().await;
    assert_eq!(
        (mailbox, option_fields(options)),
        (
            vec![TurnInput::InterAgentCommunication(mail.into())],
            option_fields(mail_options)
        )
    );
    *session.active_turn.lock().await = None;
    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                AgentPath::root(),
                AgentPath::root(),
                Vec::new(),
                "queue only".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            TurnStartOptions::default(),
        )
        .await;
    session
        .maybe_start_turn_for_pending_work_with_sub_id("must-stay-idle".to_string())
        .await;
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.input_queue.has_pending_mailbox_items().await);
}

#[tokio::test]
async fn abort_preserves_complete_explicit_envelopes_before_queue_clear() {
    let (session, _) = make_session_and_context().await;
    let session = Arc::new(session);
    let active = ActiveTurn::default();
    let mut item = inventory("docs", &"full ".repeat(12_000));
    item.metadata = Some(CodexHarnessMetadata {
        client_authored: true,
        ..Default::default()
    });
    let mut expected = item.clone();
    let metadata = expected.metadata.get_or_insert_default();
    metadata.history_sequence = Some(1);
    metadata.sampled_through_sequence = Some(0);
    session
        .input_queue
        .extend_pending_input_for_turn_state(
            &active.turn_state,
            vec![TurnInput::ResponseItem(item)],
        )
        .await;
    session.record_active_mcp_use_before_abort(&active).await;
    let stored = session.clone_history().await.annotated_items().to_vec();
    session.input_queue.clear_pending(&active).await;
    assert_eq!(
        session.clone_history().await.annotated_items(),
        stored.as_slice()
    );
    assert_eq!(stored, vec![expected]);
    assert!(session.active_turn.lock().await.is_none());
    // The recorded block is not work that can awaken an otherwise idle thread.
    assert!(!session.input_queue.has_queued_turn_trigger().await);
}

#[tokio::test]
async fn pre_first_turn_activation_is_queued_once_without_creating_a_turn() {
    let (session, _) = make_session_and_context().await;
    let session = Arc::new(session);
    let first = McpServerKey::in_environment("first", "docs");
    let second = McpServerKey::in_environment("second", "docs");
    for server in [first.clone(), second.clone(), first.clone()] {
        session.activate_mcp_server(server).await;
    }
    assert_eq!(
        *session.mcp_prompt.first_turn_servers.lock().await,
        vec![first, second]
    );
    assert!(session.active_turn.lock().await.is_none());
    assert!(!session.input_queue.has_queued_turn_trigger().await);
    assert_eq!(session.clone_history().await.raw_items().count(), 0);
}

#[tokio::test]
async fn cancellation_while_recording_keeps_first_turn_activation_for_retry() {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let step = StepContext::for_test(Arc::new(turn));
    let server = McpServerKey::unscoped("unavailable");
    session.activate_mcp_server(server.clone()).await;
    {
        let _history_lock = session.state.lock().await;
        let mut recording = Box::pin(session.record_queued_mcp_use(&step));
        // Poll synchronously to the blocked history lock, then cancel the
        // recording before releasing it. The lock never crosses a suspension.
        assert!(recording.as_mut().now_or_never().is_none());
    }
    assert_eq!(
        *session.mcp_prompt.first_turn_servers.lock().await,
        vec![server]
    );
    session.record_queued_mcp_use(&step).await;
    assert!(
        session
            .mcp_prompt
            .first_turn_servers
            .lock()
            .await
            .is_empty()
    );
    assert_eq!(
        session
            .clone_history()
            .await
            .raw_items()
            .filter(|item| { McpServerUseInstructions::matches_response_item(item) })
            .count(),
        1
    );
    assert!(session.active_turn.lock().await.is_none());
    assert!(!session.input_queue.has_queued_turn_trigger().await);
}

#[tokio::test]
async fn new_context_window_retains_each_explicit_envelope_once_with_either_generic_policy() {
    for retain_generic in [false, true] {
        let (session, turn, _events) = make_session_and_context_with_auth_and_config_and_rx(
            CodexAuth::from_api_key("test"),
            Vec::new(),
            move |config| {
                if retain_generic {
                    config
                        .features
                        .enable(Feature::RetainClientDeveloperMessages)
                        .expect("feature");
                } else {
                    config
                        .features
                        .disable(Feature::RetainClientDeveloperMessages)
                        .expect("feature");
                }
            },
        )
        .await;
        let first = inventory("docs", &"first ".repeat(10_000));
        let mut second = inventory("docs", &"second ".repeat(10_000));
        second.metadata = Some(CodexHarnessMetadata {
            client_authored: true,
            ..Default::default()
        });
        session
            .record_mcp_use_items(turn.model_info(), vec![first, second])
            .await;
        let expected = session.clone_history().await.annotated_items().to_vec();
        let step = session
            .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
            .await
            .expect("step");
        let world = Arc::new(
            session
                .build_world_state_for_step(&step, /*new_window*/ true)
                .await
                .expect("world state"),
        );
        session
            .start_new_context_window(
                &step,
                world,
                &codex_rollout_trace::CompactionTraceContext::disabled(),
            )
            .await
            .expect("publish window");
        let actual = session
            .clone_history()
            .await
            .annotated_items()
            .iter()
            .filter(|item| McpServerUseInstructions::matches_response_item(&item.item))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
}

use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::GeneratedImageRef;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_protocol::ThreadId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::MailboxReadItem;
use codex_protocol::items::MailboxReadSelector;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ImageGenerationEndEvent;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::new_attributed_agent_message_response_item_id;
use codex_utils_absolute_path::test_support::PathBufExt;
use codex_utils_absolute_path::test_support::test_path_buf;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;

use super::PERSISTED_MCP_ARGUMENTS_MAX_BYTES;
use super::persisted_event_msg;

fn image_item(image: GeneratedImageRef) -> ImageGenerationItem {
    ImageGenerationItem {
        id: "image-1".to_string(),
        status: "completed".to_string(),
        revised_prompt: Some("paint a blue whale".to_string()),
        image,
        transparent_background: Some(false),
        failure: None,
        saved_path: None,
        input_images: Vec::new(),
        imagegen_request_id: None,
        generation_id: None,
        image_metadata: Default::default(),
    }
}

#[test]
fn paginated_image_generation_preserves_file_reference() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::Extension(ExtensionItem::ImageGeneration(image_item(
            GeneratedImageRef::File {
                file_id: "file-1".to_string(),
            },
        ))),
        started_at_ms: Some(1),
        completed_at_ms: 2,
    });

    let persisted = persisted_event_msg(&event, ThreadHistoryMode::Paginated)
        .expect("expected persisted image-generation item");
    let EventMsg::ItemCompleted(persisted) = persisted.as_ref() else {
        panic!("expected persisted image-generation item");
    };
    let TurnItem::Extension(ExtensionItem::ImageGeneration(image)) = &persisted.item else {
        panic!("expected image-generation extension item");
    };

    assert_eq!(
        image,
        &image_item(GeneratedImageRef::File {
            file_id: "file-1".to_string(),
        })
    );
}

#[test]
fn legacy_image_generation_preserves_file_reference() {
    let event = EventMsg::ImageGenerationEnd(ImageGenerationEndEvent {
        call_id: "image-1".to_string(),
        status: "completed".to_string(),
        revised_prompt: Some("paint a blue whale".to_string()),
        image: GeneratedImageRef::File {
            file_id: "file-1".to_string(),
        },
        transparent_background: Some(false),
        failure: None,
        saved_path: None,
        input_images: Vec::new(),
        generation_id: None,
        image_metadata: Default::default(),
    });

    let persisted = persisted_event_msg(&event, ThreadHistoryMode::Legacy)
        .expect("expected persisted legacy image-generation event");
    let EventMsg::ImageGenerationEnd(persisted) = persisted.as_ref() else {
        panic!("expected persisted legacy image-generation event");
    };

    assert_eq!(
        persisted.image,
        GeneratedImageRef::File {
            file_id: "file-1".to_string(),
        }
    );
}

#[test]
fn inline_image_generation_result_is_preserved() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::Extension(ExtensionItem::ImageGeneration(image_item(
            GeneratedImageRef::Inline {
                result: "base64-image".to_string(),
            },
        ))),
        started_at_ms: Some(1),
        completed_at_ms: 2,
    });

    let persisted = persisted_event_msg(&event, ThreadHistoryMode::Paginated)
        .expect("expected persisted inline image-generation item");
    let EventMsg::ItemCompleted(persisted) = persisted.as_ref() else {
        panic!("expected persisted inline image-generation item");
    };
    let TurnItem::Extension(ExtensionItem::ImageGeneration(image)) = &persisted.item else {
        panic!("expected inline image-generation extension item");
    };

    assert_eq!(
        image,
        &image_item(GeneratedImageRef::Inline {
            result: "base64-image".to_string(),
        })
    );
}

fn persisted_mcp_call(call: McpToolCallItem) -> McpToolCallItem {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        thread_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::McpToolCall(call),
        content_token_count: None,
        started_at_ms: None,
        completed_at_ms: 2,
    });
    let EventMsg::ItemCompleted(ItemCompletedEvent {
        item: TurnItem::McpToolCall(call),
        ..
    }) = persisted_event_msg(&event, ThreadHistoryMode::Paginated)
        .unwrap()
        .into_owned()
    else {
        panic!("expected MCP completion");
    };
    call
}

#[test]
fn paginated_mcp_arguments_use_encoded_bytes_and_preserve_widget_account_checks() {
    let mut call: McpToolCallItem = serde_json::from_value(json!({
        "id": "call", "server": "codex_apps", "tool": "show", "status": "completed",
        "mcpAppResourceUri": "ui://widget", "linkId": "requested", "connectorId": "app",
        "mcpAppUi": {"resourceUri": "ui://widget", "preferredModelDisplayMode": "inline"},
        "arguments": {"link_id": "requested", "q": ""},
        "result": {"content": [{"type": "text", "text": "ok"}]}
    }))
    .unwrap();
    let padding =
        PERSISTED_MCP_ARGUMENTS_MAX_BYTES - serde_json::to_vec(&call.arguments).unwrap().len();
    let query = format!("\n{}", "x".repeat(padding - 2));
    call.arguments["q"] = json!(query);
    assert_eq!(persisted_mcp_call(call.clone()), call);

    call.arguments["q"] = json!(format!("{query}x"));
    let mut expected = call.clone();
    expected.arguments = json!(null);
    assert_eq!(persisted_mcp_call(call.clone()), expected);

    call.link_id = Some("other".to_string());
    let projected = persisted_mcp_call(call.clone());
    call.arguments = json!(null);
    call.mcp_app_resource_uri = None;
    call.mcp_app_ui = None;
    assert_eq!(projected, call);
}

#[test]
fn paginated_mcp_caps_arguments_and_results_independently() {
    let call = persisted_mcp_call(
        serde_json::from_value(json!({
            "id": "call", "server": "test", "tool": "update", "status": "completed",
            "arguments": {"rows": ["x".repeat(256 * 1024)]},
            "result": {"content": [{"type": "text", "text": "y".repeat(128 * 1024)}]}
        }))
        .unwrap(),
    );
    assert_eq!(call.arguments, json!(null));
    assert!(
        serde_json::to_vec(call.result.as_ref().unwrap())
            .unwrap()
            .len()
            <= 64 * 1024
    );
    assert_eq!(persisted_mcp_call(call.clone()), call);
}

#[test]
fn paginated_mcp_bounds_errors_without_a_result() {
    let call = persisted_mcp_call(
        serde_json::from_value(json!({
            "id": "call", "server": "test", "tool": "update", "status": "failed",
            "arguments": {}, "error": {"message": format!("head{}tail", "🌊".repeat(20_000))}
        }))
        .unwrap(),
    );
    let message = call.error.unwrap().message;
    assert!(message.len() <= 64 * 1024);
    assert!(message.starts_with("head"));
    assert!(message.contains("truncated for persistence"));
    assert!(message.ends_with("tail"));
}

#[test]
fn attributed_agent_input_presentation_is_persisted_in_every_history_mode() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: codex_protocol::ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::AgentMessage(AgentMessageItem {
            moderation: None,
            id: new_attributed_agent_message_response_item_id().to_string(),
            attribution: None,
            input: None,
            content: vec![AgentMessageContent::Text {
                text: "Agent message from `agent-id`:\n\nReview this.".to_string(),
            }],
            phase: Some(MessagePhase::Commentary),
            memory_citation: None,
            delivery: None,
            questions: None,
            sub_agent_completion: None,
        }),
        started_at_ms: None,
        completed_at_ms: 0,
    });

    assert_eq!(
        [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated,]
            .map(|mode| persisted_event_msg(&event, mode).is_some()),
        [true, true]
    );
}

#[test]
fn user_shell_completion_is_persisted_in_every_history_mode() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: codex_protocol::ThreadId::new(),
        turn_id: "shell-turn".to_string(),
        item: TurnItem::CommandExecution(CommandExecutionItem {
            model_context: None,
            sandbox_type: None,
            id: "shell-turn".to_string(),
            deadline_at_ms: None,
            plugin_id: None,
            script_path: None,
            process_id: Some("12345".to_string()),
            command: vec!["sleep".to_string(), "60".to_string()],
            cwd: test_path_buf("/tmp").abs().into(),
            parsed_cmd: Vec::new(),
            source: ExecCommandSource::UserShell,
            user_shell_response_handling: None,
            interaction_input: None,
            status: CommandExecutionStatus::Completed,
            aggregated_output: Some(String::new()),
            exit_code: Some(0),
            duration: Some(Duration::from_secs(1)),
        }),
        started_at_ms: Some(100),
        completed_at_ms: 200,
    });

    assert_eq!(
        [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated]
            .map(|mode| persisted_event_msg(&event, mode).is_some()),
        [true, true]
    );

    // Detached activity is retained in a bounded replay suffix but cannot replace its semantic
    // compaction boundary with an obsolete user-turn scan or a fabricated turn completion.
    let completion = codex_history::RolloutItem::EventMsg(event);
    let checkpoint =
        codex_history::RolloutItem::Compacted(Box::new(codex_history::CompactedItem {
            replacement_history: Some(Vec::new()),
            window_number: Some(1),
            ..Default::default()
        }));
    let mut scan = crate::ModelContextScan::default();
    assert_eq!(
        scan.push(completion.clone()),
        crate::ModelContextScanProgress::Continue
    );
    assert_eq!(
        scan.push(checkpoint.clone()),
        crate::ModelContextScanProgress::Complete
    );
    assert_eq!(
        serde_json::to_value(scan.finish()).expect("serialize replay scan"),
        serde_json::to_value(vec![checkpoint, completion]).expect("serialize expected replay")
    );
}

#[test]
fn mailbox_read_completion_is_persisted_in_every_history_mode() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: codex_protocol::ThreadId::new(),
        turn_id: "turn-mailbox-read".to_string(),
        item: TurnItem::MailboxRead(MailboxReadItem {
            id: "check-mail-1".to_string(),
            selector: MailboxReadSelector::All,
            consumed_count: 2,
            rejected_count: 0,
        }),
        started_at_ms: None,
        completed_at_ms: 0,
    });

    assert_eq!(
        [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated]
            .map(|mode| persisted_event_msg(&event, mode).is_some()),
        [true, true]
    );
}

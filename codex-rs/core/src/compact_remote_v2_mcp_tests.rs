use super::*;
use crate::context::ContextualUserFragment;
use codex_protocol::ResponseItemId;
use pretty_assertions::assert_eq;
use test_case::test_case;

fn message(role: &str, text: &str) -> ResponseItemEnvelope {
    ResponseItemEnvelope::new(ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: role.to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}

fn explicit_inventory(id: &str, server_name: &str, inventory: &str) -> ResponseItemEnvelope {
    let mut item: ResponseItem = ContextualUserFragment::into(McpServerUseInstructions::new(
        codex_mcp::McpServerKey::unscoped(server_name),
        inventory.to_string(),
    ));
    item.set_id(Some(ResponseItemId::with_suffix("msg", id)));
    ResponseItemEnvelope {
        item,
        metadata: Some(CodexHarnessMetadata {
            client_authored: true,
            history_truncation_token_limit: Some(1),
            user_input_order: Some(7),
            ..Default::default()
        }),
    }
}

#[test_case(false; "generic developer retention disabled")]
#[test_case(true; "generic developer retention enabled")]
fn repeated_remote_compaction_preserves_each_explicit_envelope_once(
    retain_client_developer_messages: bool,
) {
    let mut features = Features::with_defaults();
    features.set_enabled(
        Feature::RetainClientDeveloperMessages,
        retain_client_developer_messages,
    );
    let huge_inventory = serde_json::json!([{
        "description": "old ".repeat(RETAINED_MESSAGE_TOKEN_BUDGET + 1),
    }])
    .to_string();
    let mut first = explicit_inventory("first", "linear", &huge_inventory);
    first
        .metadata
        .as_mut()
        .expect("fixture metadata")
        .client_authored = false;
    let second = explicit_inventory("second", "github", r#"["issues"]"#);
    // The same accepted text in distinct envelopes is not a license to coalesce them.
    let third = explicit_inventory("third", "github", r#"["issues"]"#);
    let fourth = explicit_inventory("fourth", "linear", r#"["updated"]"#);
    let mut client = message("developer", "ordinary client instructions");
    client.metadata = Some(CodexHarnessMetadata {
        client_authored: true,
        ..Default::default()
    });
    let mut history = vec![
        first.clone(),
        message("developer", "ordinary harness context"),
        client.clone(),
        second.clone(),
        message("user", "retained prompt"),
        third.clone(),
        fourth.clone(),
    ];
    let checkpoint = ResponseItem::Compaction {
        id: None,
        encrypted_content: "opaque checkpoint".to_string(),
        internal_chat_message_metadata_passthrough: None,
    };
    let mut expected = vec![
        first,
        second,
        message("user", "retained prompt"),
        third,
        fourth,
    ];
    if retain_client_developer_messages {
        expected.insert(1, client);
    }
    expected.push(ResponseItemEnvelope {
        item: checkpoint.clone(),
        metadata: Some(CodexHarnessMetadata {
            compaction_without_file_error_sources: true,
            ..Default::default()
        }),
    });
    let mut compacted_prefix_len = 0;
    for _ in 0..2 {
        let (compacted, sanitization) = build_v2_compacted_history(
            &history,
            compacted_prefix_len,
            checkpoint.clone(),
            /*quote_guardian_replies*/ false,
            &features,
        );
        assert_eq!(compacted, expected);
        assert_eq!(sanitization, CompactedMediaSanitization::default());
        compacted_prefix_len = compacted.len();
        history = compacted;
    }
}

#[test_case(0; "zero generic budget")]
#[test_case(1; "exhausted generic budget")]
fn explicit_inventory_bypasses_budget_without_losing_attached_notice(max_tokens: usize) {
    use codex_protocol::turn_input::InjectedResponseItem;
    use codex_protocol::turn_input::ItemRetention;

    let first = explicit_inventory("first", "linear", r#"["first"]"#);
    let pinned_user = ResponseItemEnvelope::from(InjectedResponseItem {
        item: message("user", "image-bearing request").item,
        retention: ItemRetention::Always,
    });
    let notice = message(
        "developer",
        "<image_resize_notice>generated</image_resize_notice>",
    );
    let second = explicit_inventory("second", "linear", r#"["second"]"#);
    let newest = message("user", "new");
    let history = vec![
        first.clone(),
        pinned_user.clone(),
        notice.clone(),
        second.clone(),
        newest.clone(),
    ];
    let mut expected = vec![first, pinned_user, notice, second];
    if max_tokens > 0 {
        expected.push(newest);
    }
    assert_eq!(
        truncate_retained_messages_for_remote_compaction_with_audio(
            history,
            max_tokens,
            &FileAudioDurations::default()
        ),
        expected,
    );
}

#[test]
fn oversized_retained_output_preserves_older_explicit_inventory() {
    let inventory = explicit_inventory("first", "linear", r#"["first"]"#);
    let newest = message("user", "new");
    let oversized = ResponseItemEnvelope {
        item: ResponseItem::FunctionCallOutput {
            id: None,
            call_id: None,
            name: Some("task_details".to_string()),
            namespace: None,
            output: codex_protocol::models::FunctionCallOutputPayload::from_text(
                "details ".repeat(1_000),
            ),
            internal_chat_message_metadata_passthrough: None,
        },
        metadata: Some(CodexHarnessMetadata {
            client_authored: true,
            ..Default::default()
        }),
    };
    assert_eq!(
        truncate_retained_messages_for_remote_compaction_with_audio(
            vec![
                inventory.clone(),
                message("user", "older budgeted text"),
                oversized,
                newest.clone(),
            ],
            /*max_tokens*/ 64,
            &FileAudioDurations::default()
        ),
        vec![inventory, newest],
    );
}

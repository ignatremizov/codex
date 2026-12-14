use super::*;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::SubAgentCompletionModelVisibility;
use codex_protocol::protocol::UserShellCommandFinalDelivery;
use codex_protocol::protocol::UserShellCommandResponseHandling;
use codex_protocol::protocol::sub_agent_completion_item_with_visibility;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;

fn completed(thread_id: ThreadId, item: TurnItem) -> EventMsg {
    EventMsg::ItemCompleted(ItemCompletedEvent {
        thread_id,
        turn_id: "turn".to_owned(),
        item,
        content_token_count: None,
        started_at_ms: None,
        completed_at_ms: 2,
    })
}

fn command(id: &str, marker: &str, source: ExecCommandSource) -> CommandExecutionItem {
    CommandExecutionItem {
        sandbox_type: None,
        model_context: None,
        id: id.into(),
        deadline_at_ms: None,
        plugin_id: None,
        script_path: None,
        process_id: None,
        command: vec!["printf".into(), marker.into()],
        cwd: PathUri::parse("file:///workspace").expect("test path URI"),
        parsed_cmd: Vec::new(),
        source,
        user_shell_response_handling: (source == ExecCommandSource::UserShell).then_some(
            UserShellCommandResponseHandling {
                final_delivery: UserShellCommandFinalDelivery::PresentationOnly,
                queue_command: false,
            },
        ),
        interaction_input: None,
        status: CommandExecutionStatus::Completed,
        aggregated_output: Some(format!("output from {marker}")),
        exit_code: Some(0),
        duration: None,
    }
}

#[test]
fn recording_and_restore_exclude_presentation_only_shell_and_agent_output() {
    let owner = ThreadId::new();
    let public = completed(
        owner,
        TurnItem::CommandExecution(command("public", "ordinary", ExecCommandSource::Agent)),
    );
    let private = completed(
        owner,
        TurnItem::CommandExecution(command(
            "private",
            "private-shell",
            ExecCommandSource::UserShell,
        )),
    );
    let mut missing_policy = command(
        "unknown-policy",
        "unknown-shell",
        ExecCommandSource::UserShell,
    );
    missing_policy.user_shell_response_handling = None;
    let missing_policy = completed(owner, TurnItem::CommandExecution(missing_policy));
    let hidden_result = completed(
        owner,
        TurnItem::AgentMessage(
            sub_agent_completion_item_with_visibility(
                "/root/private-worker",
                &AgentStatus::Completed(Some("private-agent".to_owned())),
                SubAgentCompletionModelVisibility::NotVisible,
            )
            .expect("private completion"),
        ),
    );
    let visible_result = completed(
        owner,
        TurnItem::AgentMessage(
            sub_agent_completion_item_with_visibility(
                "/root/public-worker",
                &AgentStatus::Completed(Some("public-agent".to_owned())),
                SubAgentCompletionModelVisibility::Visible,
            )
            .expect("visible completion"),
        ),
    );
    let inherited = completed(
        ThreadId::new(),
        TurnItem::CommandExecution(command(
            "inherited",
            "parent-activity",
            ExecCommandSource::Agent,
        )),
    );

    let activity = CompactionActivity::default();
    for event in [
        &public,
        &private,
        &missing_policy,
        &hidden_result,
        &visible_result,
    ] {
        activity.record("turn", event);
    }
    let expected = [
        "Command (Completed): printf ordinary\nExit code: 0\noutput from ordinary",
        "Agent \"/root/public-worker\" (Completed)\npublic-agent",
    ];
    let recorded = || {
        let buffer = activity.buffer.lock().unwrap();
        buffer
            .rows
            .iter()
            .map(|row| row.text.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(recorded(), expected);
    activity.restore(
        &[
            RolloutItem::EventMsg(inherited),
            RolloutItem::EventMsg(public),
            RolloutItem::EventMsg(private),
            RolloutItem::EventMsg(missing_policy),
            RolloutItem::EventMsg(hidden_result),
            RolloutItem::EventMsg(visible_result),
        ],
        Some(owner),
    );
    assert_eq!(recorded(), expected);
}

#[test]
fn mcp_activity_includes_plain_text_but_not_payloads_or_annotations() {
    let mcp = completed(
        ThreadId::new(),
        TurnItem::McpToolCall(McpToolCallItem {
            id: "mcp-id".into(),
            server: "document-server".into(),
            environment_id: None,
            tool: "search".into(),
            arguments: serde_json::json!({"query": "private arguments"}),
            connector_id: None,
            mcp_app_resource_uri: Some("private resource".into()),
            mcp_app_ui: None,
            link_id: None,
            app_name: None,
            action_name: None,
            plugin_id: None,
            read_only_hint: Some(true),
            status: McpToolCallStatus::Completed,
            result: Some(CallToolResult {
                content: vec![
                    serde_json::json!({"type": "text", "text": "Found the release notes"}),
                    serde_json::json!({"type": "text", "text": "private block", "_meta": {"private": true}}),
                    serde_json::json!({"type": "text", "text": "{\"private\": \"encoded data\"}"}),
                    serde_json::json!({"type": "image", "data": "private bytes"}),
                ],
                structured_content: Some(serde_json::json!({"private": "structured result"})),
                is_error: Some(false),
                meta: Some(serde_json::json!({"private": true})),
            }),
            error: None,
            duration: None,
        }),
    );
    assert_eq!(
        projection::event("turn", &mcp),
        Some((
            "turn",
            "mcp-id",
            "MCP tool \"search\" (Completed)\nFound the release notes".to_owned()
        ))
    );
}

#[test]
fn retirement_keeps_later_activity_within_both_budgets() {
    let activity = CompactionActivity::default();
    let cutoff = {
        let mut buffer = activity.buffer.lock().unwrap();
        for index in 0..MAX_ROWS + 2 {
            buffer.push("turn", &index.to_string(), format!("Activity {index}"));
        }
        assert_eq!(buffer.rows.len(), MAX_ROWS);
        let cutoff = ActivityCutoff(buffer.sequence);
        buffer.push("turn", "suffix", "later activity".to_owned());
        cutoff
    };
    activity.retire_through(cutoff);
    let mut buffer = activity.buffer.lock().unwrap();
    assert_eq!(
        buffer
            .rows
            .iter()
            .map(|row| row.text.as_ref())
            .collect::<Vec<_>>(),
        ["later activity"]
    );
    for index in 0..25 {
        buffer.push("turn", &format!("suffix-{index}"), "界".repeat(300));
    }
    assert!(buffer.bytes <= MAX_BYTES);
    assert!(
        buffer
            .rows
            .iter()
            .all(|row| row.text.len() <= MAX_ROW_BYTES)
    );
}

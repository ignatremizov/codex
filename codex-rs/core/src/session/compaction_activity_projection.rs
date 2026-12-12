//! Allowlisted transcript presentation. Never serialize a whole event into summary evidence.

use super::MAX_ROW_BYTES;
use codex_app_server_protocol::CommandExecutionPresentation;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::plain_output_text;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::SubAgentCompletionModelVisibility;
use codex_protocol::protocol::SubAgentCompletionStatus;
use codex_protocol::protocol::UserShellCommandFinalDelivery;
use codex_protocol::protocol::UserShellCommandResponseHandling;
use codex_protocol::protocol::sub_agent_completion_model_visibility_from_response_item_id;
use codex_protocol::protocol::sub_agent_completion_status_from_response_item_id;
use codex_protocol::protocol::sub_agent_completion_transcript_parts;
use codex_utils_path_uri::PathUri;

const LABEL_BYTES: usize = 96;
const MAX_PATHS: usize = 5;

pub(super) fn event<'a>(
    event_turn_id: &'a str,
    event: &'a EventMsg,
) -> Option<(&'a str, &'a str, String)> {
    let (turn_id, item_id, mut text) = match event {
        EventMsg::ItemCompleted(event) => {
            let (id, text) = completed_item(&event.item)?;
            (event.turn_id.as_str(), id, text)
        }
        EventMsg::ExecCommandEnd(event)
            if event.interaction_input.is_none()
                && command_visible_to_models(event.source, event.user_shell_response_handling) =>
        {
            (
                event.turn_id.as_str(),
                event.call_id.as_str(),
                command(
                    &event.command,
                    &event.cwd,
                    &format!("{:?}", event.status),
                    Some(event.exit_code),
                    Some(&event.aggregated_output),
                ),
            )
        }
        EventMsg::PatchApplyEnd(event) => (
            event.turn_id.as_str(),
            event.call_id.as_str(),
            file_changes(&format!("{:?}", event.status), event.changes.keys()),
        ),
        EventMsg::McpToolCallEnd(event) => (
            event.turn_id.as_str(),
            event.call_id.as_str(),
            mcp_tool(
                &event.invocation.tool,
                event.result.as_ref().map_or_else(
                    |_| "Failed",
                    |result| {
                        if result.is_error == Some(true) {
                            "Failed"
                        } else {
                            "Completed"
                        }
                    },
                ),
                event.result.as_ref().ok(),
            ),
        ),
        EventMsg::SubAgentActivity(event) => (
            event_turn_id,
            event.event_id.as_str(),
            agent_activity(&format!("{:?}", event.kind), event.agent_path.as_ref()),
        ),
        _ => return None,
    };
    text.truncate(text.floor_char_boundary(MAX_ROW_BYTES));
    Some((
        if turn_id.is_empty() {
            event_turn_id
        } else {
            turn_id
        },
        item_id,
        text,
    ))
}

fn completed_item(item: &TurnItem) -> Option<(&str, String)> {
    let (id, text) = match item {
        TurnItem::CommandExecution(item)
            if item.status != CommandExecutionStatus::InProgress
                && item.interaction_input.is_none()
                && command_visible_to_models(item.source, item.user_shell_response_handling) =>
        {
            (
                &item.id,
                command(
                    &item.command,
                    &item.cwd,
                    &format!("{:?}", item.status),
                    item.exit_code,
                    item.aggregated_output.as_deref(),
                ),
            )
        }
        TurnItem::FileChange(item) => (
            &item.id,
            file_changes(&format!("{:?}", item.status.as_ref()?), item.changes.keys()),
        ),
        TurnItem::McpToolCall(item) => (
            &item.id,
            mcp_tool(
                &item.tool,
                &format!("{:?}", item.status),
                item.result.as_ref(),
            ),
        ),
        TurnItem::DynamicToolCall(item) => (
            &item.id,
            format!("Tool {:?} ({:?})", field(&item.tool), item.status),
        ),
        TurnItem::CollabAgentToolCall(item) => {
            let mut line = format!("Agent activity {:?} ({:?})", item.tool, item.status);
            for agent in item.receiver_agents.iter().take(4) {
                if let Some(label) = agent
                    .task_path
                    .as_deref()
                    .or(agent.agent_nickname.as_deref())
                {
                    line.push_str(": ");
                    line.push_str(field(label));
                }
            }
            // A wait can own the public terminal item instead of publishing a separate
            // agent message. Do not copy prompts or status message bodies from other tools.
            if item.owns_completion_presentation()
                && let Some(owned) = &item.completion_presentation_agent_ids
            {
                for agent in owned.iter().take(4) {
                    if let Some(AgentStatus::Completed(Some(text))) = item.agents_states.get(agent)
                    {
                        append_text(&mut line, text);
                    }
                }
            }
            (&item.id, line)
        }
        TurnItem::SubAgentActivity(item) => (
            &item.id,
            agent_activity(&format!("{:?}", item.kind), item.agent_path.as_ref()),
        ),
        TurnItem::UserAgentControl(item) => (
            &item.id,
            format!("Agent control {:?} ({:?})", item.action, item.status),
        ),
        TurnItem::AgentMessage(item)
            if item.has_sub_agent_completion_identity()
                && sub_agent_completion_model_visibility_from_response_item_id(&item.id)
                    == Some(SubAgentCompletionModelVisibility::Visible) =>
        {
            let [AgentMessageContent::Text { text }] = item.content.as_slice() else {
                return None;
            };
            let (agent, text) = sub_agent_completion_transcript_parts(text)?;
            let status = sub_agent_completion_status_from_response_item_id(&item.id)?;
            let mut line = format!("Agent {:?} ({status:?})", field(agent));
            if status == SubAgentCompletionStatus::Completed {
                append_text(&mut line, text);
            }
            (&item.id, line)
        }
        _ => return None,
    };
    Some((id, text))
}

fn command_visible_to_models(
    source: ExecCommandSource,
    user_shell: Option<UserShellCommandResponseHandling>,
) -> bool {
    if user_shell.is_some_and(|handling| {
        handling.final_delivery == UserShellCommandFinalDelivery::PresentationOnly
    }) {
        return false;
    }
    match source {
        ExecCommandSource::Agent | ExecCommandSource::UnifiedExecStartup => true,
        ExecCommandSource::UnifiedExecInteraction => false,
        ExecCommandSource::UserShell => user_shell.is_some(),
    }
}

fn mcp_tool(
    tool: &str,
    status: &str,
    result: Option<&codex_protocol::mcp::CallToolResult>,
) -> String {
    let mut line = format!("MCP tool {:?} ({status})", field(tool));
    // Use only unannotated display text, not arguments, structured data, app UI,
    // attachment URIs or provider error objects.
    if let Some(result) = result {
        for text in result
            .content
            .iter()
            .take(12)
            .filter_map(plain_output_text)
            .take(3)
        {
            append_text(&mut line, text);
        }
    }
    line
}

fn command(
    argv: &[String],
    cwd: &PathUri,
    status: &str,
    exit_code: Option<i32>,
    output: Option<&str>,
) -> String {
    // Use the same command formatting and recognized-secret redaction as the API.
    // Reject oversized arguments as a unit so truncation cannot defeat that redaction.
    let mut line = if argv.len() <= 32 && argv.iter().map(String::len).sum::<usize>() <= 512 {
        let visible = CommandExecutionPresentation::from_raw(argv, &[], cwd);
        format!("Command ({status}): {}", visible.command)
    } else {
        format!("Command ({status}): [long command omitted]")
    };
    if let Some(code) = exit_code {
        line.push_str(&format!("\nExit code: {code}"));
    }
    if let Some(output) = output {
        append_text(&mut line, output);
    }
    line
}

fn file_changes<'a>(
    status: &str,
    paths: impl ExactSizeIterator<Item = &'a std::path::PathBuf>,
) -> String {
    let count = paths.len();
    let mut line = format!("File changes ({status}, {count} paths)");
    for path in paths.take(MAX_PATHS) {
        append_text(&mut line, field(&path.to_string_lossy()));
    }
    line
}

fn agent_activity(kind: &str, path: &str) -> String {
    format!("Agent activity {kind}: {:?}", field(path))
}

fn field(text: &str) -> &str {
    text[..text.floor_char_boundary(LABEL_BYTES)].trim()
}

fn append_text(line: &mut String, text: &str) {
    let available = MAX_ROW_BYTES.saturating_sub(line.len()).saturating_sub(1);
    let snippet = text[..text.floor_char_boundary(available)].trim();
    if !snippet.is_empty() {
        line.push('\n');
        line.push_str(snippet);
    }
}

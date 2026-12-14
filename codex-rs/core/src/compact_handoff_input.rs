//! Projects a frozen compaction input for a separate, tool-free handoff request.

use codex_context_fragments::COMPACTION_SUMMARY_KIND;
use codex_context_fragments::ContextualUserFragment;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemProvenance;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::InterAgentCommunication;

use crate::config::RemoteCompactionHandoffInput;
use crate::context::UserShellCommand;

const OMITTED_TOOL_RESULT: &str = "[Tool result omitted]";
const OMITTED_MEDIA: &str = "[Media omitted]";

pub(crate) fn project<'a>(
    source: impl IntoIterator<Item = &'a ResponseItem>,
    settings: RemoteCompactionHandoffInput,
) -> Vec<ResponseItem> {
    source
        .into_iter()
        .filter_map(|item| match item {
            ResponseItem::CompactionTrigger { .. } => None,
            ResponseItem::AdditionalTools { .. } if !settings.developer_instructions => None,
            ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                if !settings.prior_checkpoints =>
            {
                None
            }
            ResponseItem::AgentMessage { .. } if !settings.agent_messages => None,
            ResponseItem::Message { .. } => project_message(item, settings),
            ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
                if !settings.tool_results || !settings.media =>
            {
                let mut projected = item.clone();
                if let ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } = &mut projected
                    && project_tool_output(output, settings)
                {
                    projected.set_id(/*new_id*/ None);
                    projected.clear_internal_chat_message_metadata_passthrough();
                }
                Some(projected)
            }
            ResponseItem::ToolSearchOutput { .. } if !settings.tool_results => {
                let mut projected = item.clone();
                if let ResponseItem::ToolSearchOutput { tools, .. } = &mut projected {
                    tools.clear();
                }
                projected.set_id(/*new_id*/ None);
                projected.clear_internal_chat_message_metadata_passthrough();
                Some(projected)
            }
            ResponseItem::ImageGenerationCall { .. } if !settings.tool_results => None,
            ResponseItem::ImageGenerationCall { .. } if !settings.media => {
                let mut projected = item.clone();
                if let ResponseItem::ImageGenerationCall { result, .. } = &mut projected {
                    result.clear();
                }
                projected.set_id(/*new_id*/ None);
                projected.clear_encrypted_content();
                Some(projected)
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::Other
            | ResponseItem::Reasoning { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. } => Some(item.clone()),
        })
        .collect()
}

fn project_message(
    item: &ResponseItem,
    settings: RemoteCompactionHandoffInput,
) -> Option<ResponseItem> {
    if settings.prior_checkpoints
        && settings.agent_messages
        && settings.developer_instructions
        && settings.tool_results
        && settings.media
    {
        return Some(item.clone());
    }

    let ResponseItem::Message {
        role,
        content,
        encrypted_content,
        internal_chat_message_metadata_passthrough: metadata,
        ..
    } = item
    else {
        return None;
    };
    if (!settings.developer_instructions && role == "developer")
        || (!settings.agent_messages
            && role == "assistant"
            && InterAgentCommunication::is_message_content(content))
    {
        return None;
    }

    // Keep annotations attached to their original content positions when a mixed
    // message contains both excluded fragments and text that should still be sent.
    let kinds = metadata
        .as_ref()
        .and_then(|metadata| metadata.content_item_kinds.as_deref())
        .unwrap_or_default();
    let sources = metadata
        .as_ref()
        .and_then(|metadata| metadata.content_item_metadata.as_deref())
        .unwrap_or_default();
    let retain = |(index, part): (usize, &ContentItem)| {
        let kind = kinds.get(index).map(ContentItemKind::as_str);
        let omit_checkpoint = !settings.prior_checkpoints
            && (kind == Some(COMPACTION_SUMMARY_KIND)
                || (role == "user"
                    && matches!(part, ContentItem::InputText { text }
                        if crate::compact::is_summary_message(text))));
        let omit_agent_mail = !settings.agent_messages
            && matches!(
                kind,
                Some(
                    "multi_agent.attributed_agent_message"
                        | "multi_agent.inter_agent_message"
                        | "multi_agent.inter_agent_completion_message"
                        | "multi_agent.subagent_commentary"
                        | "multi_agent.subagent_notification"
                        | "agent_message_board.notification"
                )
            );
        let omit_instructions = !settings.developer_instructions
            && matches!(
                sources.get(index).map(|source| &source.provenance),
                Some(ContentItemProvenance::DeveloperInstructions { .. })
            );
        let omit_shell_result = !settings.tool_results
            && (kind == Some("shell.user_command")
                || (kind.is_none_or(|kind| kind == "unknown")
                    && role == "user"
                    && matches!(part, ContentItem::InputText { text }
                        if UserShellCommand::matches_text(text))));
        !(omit_checkpoint || omit_agent_mail || omit_instructions || omit_shell_result)
    };
    let retained = if settings.media {
        content
            .iter()
            .enumerate()
            .filter(|part| retain(*part))
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    } else {
        // The labels adjacent to a media item are harness framing, not user text.
        crate::event_mapping::user_input_parts(content)
            .filter(|part| retain(*part))
            .filter_map(|(index, part)| {
                matches!(
                    part,
                    ContentItem::InputText { .. } | ContentItem::OutputText { .. }
                )
                .then_some(index)
            })
            .collect()
    };
    let suppress_encrypted = !settings.media && encrypted_content.is_some();
    if retained.len() == content.len() && !suppress_encrypted {
        return Some(item.clone());
    }
    if retained.is_empty() {
        return None;
    }

    let mut projected = item.clone();
    if retained.len() != content.len() {
        let mut retain = retained.into_iter().peekable();
        let parts = to_annotated_content(&mut projected)?
            .into_iter()
            .enumerate()
            .filter_map(|(index, part)| retain.next_if_eq(&index).map(|_| part))
            .collect();
        set_annotated_content(&mut projected, parts)?;
    }
    // The original identity and encrypted replay no longer describe the projected item.
    projected.set_id(/*new_id*/ None);
    projected.clear_encrypted_content();
    Some(projected)
}

fn project_tool_output(
    output: &mut FunctionCallOutputPayload,
    settings: RemoteCompactionHandoffInput,
) -> bool {
    if !settings.tool_results {
        *output = FunctionCallOutputPayload::from_text(OMITTED_TOOL_RESULT.to_string());
        return true;
    }
    let Some(parts) = output.content_items_mut() else {
        return false;
    };
    let old_len = parts.len();
    parts.retain(|part| matches!(part, FunctionCallOutputContentItem::InputText { .. }));
    if old_len == parts.len() {
        return false;
    }
    if parts.is_empty() {
        *output = FunctionCallOutputPayload::from_text(OMITTED_MEDIA.to_string());
    }
    true
}

#[cfg(test)]
#[path = "compact_handoff_input_tests.rs"]
mod tests;

//! Local compaction output limits and human-readable checkpoint metadata.

use std::path::Path;
use std::time::Duration;

use super::CompactedUserMessage;
use super::SUMMARY_PREFIX;
use super::annotated_user_messages;
use super::content_items_to_text;
use crate::compact_remote_v2::retained_client_items;
use crate::context::world_state::ActiveInputContext;
use crate::session::FileAudioDurations;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::truncate_annotated_text;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;

pub(super) const COMPACT_TURN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const COMPACT_LARGE_TURN_CHAR_THRESHOLD: usize = 2_000;
const COMPACT_LARGE_TURN_MAX: usize = 8;
const DEFAULT_MODEL_CONTEXT_WINDOW_TOKENS: usize = 272_000;

pub(super) fn compaction_output_token_limit(model_context_window: Option<i64>) -> usize {
    let window = model_context_window
        .and_then(|window| usize::try_from(window).ok())
        .unwrap_or(DEFAULT_MODEL_CONTEXT_WINDOW_TOKENS);
    (window / 2).max(1)
}

pub(super) fn output_tokens_for_item(item: &ResponseItem) -> usize {
    match item {
        ResponseItem::Message { role, content, .. } if role == "assistant" => {
            content_items_to_text(content)
                .as_deref()
                .map(approx_token_count)
                .unwrap_or_default()
        }
        _ => 0,
    }
}

pub(super) fn summary_for_event(summary_text: &str) -> Option<String> {
    let text = summary_text
        .strip_prefix(SUMMARY_PREFIX)
        .and_then(|text| text.strip_prefix('\n'))
        .unwrap_or(summary_text);
    let text = text
        .split_once("\n\n[SESSION_METADATA]\n")
        .map(|(text, _)| text)
        .unwrap_or(text)
        .trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub(super) fn build_session_metadata_block(
    session_id: &codex_protocol::ThreadId,
    rollout_path: Option<&Path>,
    user_messages: &[CompactedUserMessage<'_>],
    recent_turns_in_prompt: usize,
) -> String {
    let rollout_path = rollout_path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(unavailable)".to_string());
    let turn_count = user_messages.len();
    let mut lines = vec![
        "[SESSION_METADATA]".to_string(),
        format!("session_id: {session_id}"),
        format!("rollout_path: {rollout_path}"),
        format!("user_turn_count: {turn_count}"),
        format!("recent_turns_in_prompt: {recent_turns_in_prompt}"),
    ];

    let large_turns: Vec<(usize, usize)> = user_messages
        .iter()
        .rev()
        .enumerate()
        .filter_map(|(index_from_end, message)| {
            let char_count = message.message.chars().count();
            if char_count >= COMPACT_LARGE_TURN_CHAR_THRESHOLD {
                Some((index_from_end, char_count))
            } else {
                None
            }
        })
        .take(COMPACT_LARGE_TURN_MAX)
        .collect();

    if !large_turns.is_empty() {
        lines.push(format!(
            "large_user_turn_char_counts (threshold {COMPACT_LARGE_TURN_CHAR_THRESHOLD}, newest first):"
        ));
        for (index_from_end, char_count) in large_turns {
            lines.push(format!(
                "turn_index_from_end: {index_from_end}, chars: {char_count}"
            ));
        }
    }

    lines.push("[/SESSION_METADATA]".to_string());
    lines.join("\n")
}

/// Preserve exact source parts while deduplicating explicitly retained history.
pub(super) fn compacted_history_prefix(
    active: &ActiveInputContext<'_>,
    items: &[ResponseItemEnvelope],
    max_tokens: usize,
    audio_durations: &FileAudioDurations,
) -> Vec<ResponseItemEnvelope> {
    // An injected user message can qualify under both budgets. Its position
    // identifies the occurrence even if another message has the same client ID.
    let mut selected = retained_client_items(
        items,
        audio_durations,
        ResponseItemEnvelope::is_always_retained,
        /*window_features*/ None,
    );
    selected.extend(
        items
            .iter()
            .enumerate()
            .filter(|(_, envelope)| {
                crate::context::McpServerUseInstructions::matches_response_item(&envelope.item)
            })
            .map(|(position, envelope)| (position, envelope.clone())),
    );
    if max_tokens > 0 {
        let mut remaining = max_tokens;
        for (position, message) in annotated_user_messages(items).rev() {
            if remaining == 0 {
                break;
            }
            let tokens = approx_token_count(&message.message);
            let ResponseItem::Message {
                id,
                content,
                internal_chat_message_metadata_passthrough,
                ..
            } = message.original
            else {
                continue;
            };
            // A user already selected by retained_client_items is explicitly pinned.
            if selected.contains_key(&position) {
                continue;
            }
            if crate::compacted_history_retention::contains_atomic_compacted_media(content) {
                let mut envelope = items[position].clone();
                if tokens <= remaining {
                    selected.insert(position, envelope);
                    remaining -= tokens;
                    continue;
                }
                if let crate::compacted_history_retention::RetainedMessageTruncation::Retained(
                    item,
                ) = crate::compacted_history_retention::truncate_retained_message_to_token_budget(
                    envelope.item,
                    remaining,
                ) {
                    envelope.item = *item;
                    if let Some(metadata) = &mut envelope.metadata {
                        metadata.mark_retained_sources_incomplete();
                    }
                    selected.insert(position, envelope);
                }
                break;
            }
            let mut harness_metadata = message.harness_metadata.cloned();
            if let Some(metadata) = &mut harness_metadata {
                metadata.file_audio_transcripts.clear();
                metadata.inline_audio_transcripts.clear();
            }
            let preserve_content = tokens <= remaining
                && content
                    .iter()
                    .all(|part| matches!(part, ContentItem::InputText { .. }));
            let mut item = ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: id.clone(),
                role: "user".to_owned(),
                content: if preserve_content {
                    content.clone()
                } else {
                    Vec::new()
                },
                phase: None,
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
            };
            if !preserve_content {
                // Select text and its annotations by the same source index.
                // Do not clone discarded images/audio or infer their text's source.
                let metadata = internal_chat_message_metadata_passthrough.as_ref();
                let mut parts: Vec<_> = crate::event_mapping::user_input_parts(content)
                    .filter_map(|(index, part)| {
                        let ContentItem::InputText { text } = part else {
                            return None;
                        };
                        let kind = metadata
                            .and_then(|metadata| metadata.content_item_kinds.as_ref())
                            .and_then(|kinds| kinds.get(index))
                            .cloned()
                            .unwrap_or_else(|| ContentItemKind("unknown".to_string()));
                        let source = metadata
                            .and_then(|metadata| metadata.content_item_metadata.as_ref())
                            .and_then(|sources| sources.get(index))
                            .cloned()
                            .unwrap_or_default();
                        Some(AnnotatedContent::text(text, kind, source))
                    })
                    .collect();
                if parts.is_empty() {
                    // Preserve the existing empty-text fallback for media-only input.
                    parts.push(AnnotatedContent::new(
                        ContentItem::InputText {
                            text: String::new(),
                        },
                        ContentItemKind("unknown".to_string()),
                    ));
                }
                set_annotated_content(&mut item, truncate_annotated_text(parts, remaining));
            }
            if tokens > remaining
                && let Some(metadata) = &mut harness_metadata
            {
                metadata.mark_retained_sources_incomplete();
            }
            selected.insert(
                position,
                ResponseItemEnvelope {
                    item,
                    metadata: harness_metadata,
                },
            );
            remaining = remaining.saturating_sub(tokens);
        }
    }
    active.retain(items, &mut selected);
    selected.into_values().collect()
}

#[cfg(test)]
#[path = "compact_output_tests.rs"]
mod tests;

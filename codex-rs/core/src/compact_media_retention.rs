//! Local compaction media retention, preserving source envelopes and atomic fragments.
use super::*;
use codex_utils_output_truncation::approx_token_count;
#[cfg(test)]
pub(super) fn build_compacted_history_preserving_mcp_context(
    history_items: &[ResponseItemEnvelope],
    summary_text: &str,
    max_tokens: usize,
) -> Vec<ResponseItemEnvelope> {
    build_compacted_history_with_limit(
        &ActiveInputContext::default(),
        history_items,
        summary_text,
        max_tokens,
        &FileAudioDurations::default(),
    )
}

#[cfg(test)]
pub(super) fn build_local_compacted_history(
    history_items: &[ResponseItemEnvelope],
    compacted_prefix_len: usize,
    summary_text: &str,
) -> Vec<ResponseItemEnvelope> {
    let mut items = local_compacted_history_prefix(
        &ActiveInputContext::default(),
        history_items,
        compacted_prefix_len,
        &FileAudioDurations::default(),
    );
    append_compaction_summary(&mut items, summary_text);
    items
}

pub(super) fn local_compacted_history_prefix(
    active: &ActiveInputContext<'_>,
    history_items: &[ResponseItemEnvelope],
    compacted_prefix_len: usize,
    audio_durations: &FileAudioDurations,
) -> Vec<ResponseItemEnvelope> {
    let mut replacement_history_items = history_items.to_vec();
    let compacted_prefix_len = compacted_prefix_len.min(replacement_history_items.len());
    let mut raw_items = replacement_history_items
        .iter()
        .map(|envelope| envelope.item.clone())
        .collect::<Vec<_>>();
    let _ = crate::context::sanitize_compacted_media_prefix(&mut raw_items, compacted_prefix_len);
    crate::context::expire_compacted_media_references(&mut raw_items[..compacted_prefix_len]);
    let _ = crate::context::sanitize_compacted_media(&mut raw_items[compacted_prefix_len..]);
    for (envelope, item) in replacement_history_items.iter_mut().zip(raw_items) {
        if envelope.item != item {
            if let Some(metadata) = &mut envelope.metadata {
                metadata.mark_retained_sources_incomplete();
            }
            envelope.item = item;
        }
    }
    let current_items = replacement_history_items[compacted_prefix_len..]
        .iter()
        .map(|envelope| envelope.item.clone())
        .collect::<Vec<_>>();
    let current_omission_text = compacted_image_omission_text(&current_items).map(str::to_owned);
    let retained_message_budget = current_omission_text
        .as_deref()
        .map_or(COMPACT_USER_MESSAGE_MAX_TOKENS, |omission| {
            COMPACT_USER_MESSAGE_MAX_TOKENS.saturating_sub(approx_token_count(omission))
        });
    let mut compacted_history = compacted_history_prefix(
        active,
        &replacement_history_items,
        retained_message_budget,
        audio_durations,
    );
    let compacted_items = compacted_history
        .iter()
        .map(|envelope| envelope.item.clone())
        .collect::<Vec<_>>();
    if compacted_image_omission_text(&compacted_items).is_none()
        && let Some(omission_text) = current_omission_text
    {
        compacted_history.push(ResponseItemEnvelope::new(
            standalone_compacted_image_omission_message(omission_text),
        ));
    }
    compacted_history
}

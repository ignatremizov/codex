//! Representation-only media retention for a remote compaction replacement.

use super::*;

#[cfg(test)]
pub(super) fn build_v2_compacted_history(
    input: &[ResponseItemEnvelope],
    compacted_prefix_len: usize,
    compaction_output: ResponseItem,
    quote_guardian_replies: bool,
    features: &Features,
) -> (Vec<ResponseItemEnvelope>, CompactedMediaSanitization) {
    let checkpoint = crate::context_manager::rejected_audio::compaction_checkpoint(
        compaction_output,
        input
            .iter()
            .map(|envelope| (&envelope.item, envelope.metadata.as_ref())),
    );
    build_v2_compacted_history_with_audio(
        &ActiveInputContext::default(),
        input,
        compacted_prefix_len,
        checkpoint,
        quote_guardian_replies,
        features,
        &FileAudioDurations::default(),
    )
}

pub(super) fn build_v2_compacted_history_with_audio(
    active: &ActiveInputContext<'_>,
    replacement_history_input: &[ResponseItemEnvelope],
    compacted_prefix_len: usize,
    checkpoint: ResponseItemEnvelope,
    quote_guardian_replies: bool,
    features: &Features,
    audio_durations: &FileAudioDurations,
) -> (Vec<ResponseItemEnvelope>, CompactedMediaSanitization) {
    let pending_sequence =
        crate::compact_pending_input::pending_mail_sequence(replacement_history_input);
    let compacted_prefix_len = compacted_prefix_len.min(replacement_history_input.len());
    let mut inherited = replacement_history_input[..compacted_prefix_len].to_vec();
    let mut current = replacement_history_input[compacted_prefix_len..].to_vec();
    let mut media_sanitization = sanitize_annotated_compacted_media(&mut inherited);
    expire_annotated_compacted_media_references(&mut inherited);
    media_sanitization.accumulate(sanitize_annotated_compacted_media(&mut current));
    let current_omission_text = compacted_image_omission_text_from_envelopes(&current);
    let should_retain = |envelope: &ResponseItemEnvelope| {
        !active.contains(envelope)
            && !matches!(
                &envelope.item,
                ResponseItem::Message { content, .. } if content.is_empty()
            )
            && (is_retained_for_remote_compaction_v2(envelope, features, quote_guardian_replies)
                || pending_sequence.is_some_and(|first| is_retained_pending_mail(envelope, first)))
    };
    if let Some(omission_text) = current_omission_text.as_ref()
        && !current.iter().any(|envelope| {
            should_retain(envelope)
                && compacted_image_omission_text(std::slice::from_ref(&envelope.item)).is_some()
        })
        && let Some(message) = current.iter_mut().rev().find(|envelope| {
            matches!(&envelope.item, ResponseItem::Message { .. }) && should_retain(envelope)
        })
        && let Some(mut content) = codex_context_fragments::to_annotated_content(&mut message.item)
    {
        content.push(annotated_compacted_image_omission(omission_text.clone()));
        let _ = codex_context_fragments::set_annotated_content(&mut message.item, content);
        if let Some(metadata) = &mut message.metadata {
            metadata.mark_retained_sources_incomplete();
        }
    }
    inherited.extend(current);
    let mut selected = select_retained_items(
        &inherited,
        should_retain,
        ResponseItemEnvelope::is_always_retained,
        /*retain_mcp_inventory*/ true,
        RETAINED_MESSAGE_TOKEN_BUDGET,
        RetainedImageBudget::Disabled,
        audio_durations,
    );
    active.retain(&inherited, &mut selected);
    let mut retained = selected.into_values().collect::<Vec<_>>();
    if compacted_image_omission_text_from_envelopes(&retained).is_none()
        && let Some(omission_text) = current_omission_text
    {
        retained.push(ResponseItemEnvelope::new(
            standalone_compacted_image_omission_message(omission_text),
        ));
        retained = truncate_retained_messages_for_remote_compaction(
            active,
            retained,
            RETAINED_MESSAGE_TOKEN_BUDGET,
            audio_durations,
        );
    }
    let retained =
        crate::compact_pending_input::insert_summary(retained, checkpoint, pending_sequence);
    (retained, media_sanitization)
}

fn sanitize_annotated_compacted_media(
    items: &mut [ResponseItemEnvelope],
) -> CompactedMediaSanitization {
    let prefix_len = items.len();
    crate::context::sanitize_compacted_media_envelopes(items, prefix_len)
}

fn expire_annotated_compacted_media_references(items: &mut [ResponseItemEnvelope]) {
    let mut raw_items = items
        .iter()
        .map(|envelope| envelope.item.clone())
        .collect::<Vec<_>>();
    expire_compacted_media_references(&mut raw_items);
    for (envelope, item) in items.iter_mut().zip(raw_items) {
        if envelope.item != item {
            if let Some(metadata) = &mut envelope.metadata {
                metadata.mark_retained_sources_incomplete();
            }
            envelope.item = item;
        }
    }
}

fn compacted_image_omission_text_from_envelopes(items: &[ResponseItemEnvelope]) -> Option<String> {
    items
        .iter()
        .find_map(|envelope| compacted_image_omission_text(std::slice::from_ref(&envelope.item)))
        .map(str::to_owned)
}

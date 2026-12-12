//! A late compaction summary revises presentation without completing another item or turn.

use super::view_history::HistoryOutput;
use super::view_history::HistoryPrint;
use super::*;
use codex_app_server_protocol::ContextCompactionSummaryUpdatedNotification;

impl ThreadView {
    pub(super) fn update_compaction_summary(
        &mut self,
        output: &mut HistoryOutput<'_>,
        update: ContextCompactionSummaryUpdatedNotification,
    ) {
        let Ok(thread_id) = ThreadId::from_string(&update.thread_id) else {
            return;
        };
        if self.chat_widget.thread_id() != Some(thread_id) {
            return;
        }
        let ThreadItemPayload::ContextCompaction {
            id,
            summary,
            message,
            decode_error,
            summary_pending: false,
            ..
        } = update.item.payload
        else {
            return;
        };
        let Some((index, previous)) =
            self.transcript_cells
                .iter()
                .enumerate()
                .find_map(|(index, cell)| {
                    let compaction = cell
                        .as_any()
                        .downcast_ref::<history_cell::CompactionCell>()?;
                    let key = compaction.pending_summary.as_ref()?;
                    (key.item_id == id && key.turn_id.as_deref() == Some(update.turn_id.as_str()))
                        .then_some((index, compaction))
                })
        else {
            // The original may not be paged in yet. Never append a replacement as a new row.
            return;
        };
        let show_summary = self.chat_widget.local_settings.tui.show_compact_summary;
        let visible_summary = show_summary
            && [summary.as_ref(), message.as_ref()]
                .into_iter()
                .flatten()
                .any(|text| !text.trim().is_empty());
        if (visible_summary
            || decode_error
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty()))
            && output.native_width.is_some()
            && output.overlay.is_none()
            && self
                .initial_history_replay_buffer
                .as_ref()
                .is_none_or(|buffer| !buffer.render_from_transcript_tail)
            && !self.native_history.contains(&self.transcript_cells[index])
        {
            // Native scrollback cannot repaint a previously printed row without clearing shell
            // output. Leave it intact and direct the reader to the updated retained transcript.
            output.print = Some(HistoryPrint::TranscriptHint);
        }
        let replacement: Arc<dyn HistoryCell> =
            Arc::new(previous.with_resolved_summary(summary, message, decode_error, show_summary));
        self.consolidate_history_range(output, index..index + 1, &replacement);
        self.transcript_cells[index] = replacement;
        if let Some(Overlay::Transcript(overlay)) = &mut output.overlay {
            overlay.replace_cells(self.transcript_cells.clone());
        }
    }
}

pub(super) fn apply_to_item(
    payload: &mut ThreadItemPayload,
    update: &ContextCompactionSummaryUpdatedNotification,
) {
    if let ThreadItemPayload::ContextCompaction {
        summary,
        message,
        decode_error,
        summary_pending,
        id,
        ..
    } = payload
        && let ThreadItemPayload::ContextCompaction {
            id: updated_id,
            summary: updated_summary,
            message: updated_message,
            decode_error: updated_error,
            summary_pending: false,
            ..
        } = &update.item.payload
        && id.as_str() == updated_id.as_str()
        && *summary_pending
    {
        summary.clone_from(updated_summary);
        message.clone_from(updated_message);
        decode_error.clone_from(updated_error);
        *summary_pending = false;
    }
}

fn summary_updates<'a>(
    events: impl IntoIterator<Item = &'a ThreadBufferedEvent>,
) -> HashMap<(&'a str, &'a str), &'a ContextCompactionSummaryUpdatedNotification> {
    let mut updates = HashMap::new();
    for event in events {
        if let ThreadBufferedEvent::Notification(notification) = event
            && let ServerNotification::ContextCompactionSummaryUpdated(update) =
                notification.as_ref()
            && matches!(
                &update.item.payload,
                ThreadItemPayload::ContextCompaction {
                    summary_pending: false,
                    ..
                }
            )
        {
            updates
                .entry((update.turn_id.as_str(), update.item.id()))
                .or_insert(update);
        }
    }
    updates
}

pub(super) fn reconcile_history_page(
    events: &VecDeque<ThreadBufferedEvent>,
    turns: &mut [Turn],
    items: &mut [(String, ThreadItemPayload)],
) -> bool {
    let updates = summary_updates(events);
    let mut has_pending = false;
    for (turn_id, item) in turns
        .iter_mut()
        .flat_map(|turn| {
            let id = turn.id.as_str();
            turn.items
                .iter_mut()
                .map(move |item| (id, &mut item.payload))
        })
        .chain(items.iter_mut().map(|(turn, item)| (turn.as_str(), item)))
    {
        if let Some(update) = updates.get(&(turn_id, item.id())) {
            apply_to_item(item, update);
        }
        has_pending |= matches!(
            item,
            ThreadItemPayload::ContextCompaction {
                summary_pending: true,
                ..
            }
        );
    }
    has_pending
}

pub(super) fn reconcile_replay(snapshot: &mut ThreadEventSnapshot) {
    let updates = summary_updates(&snapshot.events)
        .into_iter()
        .map(|((turn_id, item_id), update)| {
            (
                (turn_id.to_string(), item_id.to_string()),
                (*update).clone(),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut hydrated = HashSet::new();
    for turn in &mut snapshot.turns {
        for item in &mut turn.items {
            if matches!(item.payload, ThreadItemPayload::ContextCompaction { .. }) {
                let key = (turn.id.clone(), item.id().to_string());
                if let Some(update) = updates.get(&key) {
                    apply_to_item(&mut item.payload, update);
                }
                hydrated.insert(key);
            }
        }
    }
    snapshot.events.retain_mut(|event| {
        let ThreadBufferedEvent::Notification(notification) = event else {
            return true;
        };
        let (turn_id, item, completed) = match notification.as_mut() {
            ServerNotification::ItemStarted(started) => {
                (&started.turn_id, &mut started.item, false)
            }
            ServerNotification::ItemCompleted(completed) => {
                (&completed.turn_id, &mut completed.item, true)
            }
            _ => return true,
        };
        if !matches!(item.payload, ThreadItemPayload::ContextCompaction { .. }) {
            return true;
        }
        let key = (turn_id.clone(), item.id().to_string());
        if hydrated.contains(&key) {
            return false;
        }
        if completed && let Some(update) = updates.get(&key) {
            apply_to_item(&mut item.payload, update);
        }
        true
    });
}

pub(super) fn bind_page_cells(
    cells: &mut [Arc<dyn HistoryCell>],
    items: &[(String, ThreadItemPayload)],
) {
    let rows = cells.iter_mut().filter_map(|cell| {
        Arc::get_mut(cell)?
            .as_any_mut()
            .downcast_mut::<history_cell::CompactionCell>()
    });
    let sources = items
        .iter()
        .filter(|(_, item)| matches!(item, ThreadItemPayload::ContextCompaction { .. }));
    for (row, (turn_id, item)) in rows.zip(sources) {
        if let Some(key) = &mut row.pending_summary
            && key.item_id == item.id()
        {
            key.turn_id = Some(turn_id.clone());
        }
    }
}

#[cfg(test)]
#[path = "compaction_summary_tests.rs"]
mod tests;

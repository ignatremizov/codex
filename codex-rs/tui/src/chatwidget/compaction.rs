//! Live compaction status. Its wall clock is separate from the turn's running time,
//! and only a matching live completion contributes a duration to the transcript.

use super::*;

pub(super) const COMPACTION_HEADER: &str = "Compacting context";
pub(super) const COMPACTION_DETAILS: &str = "Making room to continue.";

#[derive(Debug)]
pub(super) struct ActiveCompaction {
    pub(super) id: String,
    pub(super) turn_id: String,
    pub(super) started_at: Instant,
    pub(super) status_message: Option<String>,
}

pub(super) struct CompactionDisplay {
    pub(super) summary: Option<String>,
    pub(super) message: Option<String>,
    pub(super) decode_error: Option<String>,
    pub(super) summary_pending: bool,
}

impl ChatWidget {
    pub(super) fn on_context_compaction_completed(
        &mut self,
        id: &str,
        turn_id: &str,
        from_replay: bool,
        display: CompactionDisplay,
    ) {
        let mut header = "Context compacted".to_string();
        if let Some(active) = self.status_state.compaction.as_ref()
            && active.id == id
            && active.turn_id == turn_id
        {
            if !from_replay {
                let elapsed = crate::status_indicator_widget::fmt_elapsed_compact(
                    active.started_at.elapsed().as_secs(),
                );
                header = format!("Context compacted · {elapsed}");
            }
            self.clear_context_compaction();
        }
        let mut cell = history_cell::new_compaction(
            header,
            display.summary,
            display.message,
            display.decode_error,
            self.local_settings.tui.show_compact_summary,
        );
        if display.summary_pending {
            // A saved pending row can outlive its summarizer after a crash. It can still receive
            // a live correction from a surviving session, but cannot promise work on replay.
            cell = cell.with_pending_summary(
                history_cell::CompactionSummaryKey {
                    turn_id: Some(turn_id.to_string()),
                    item_id: id.to_string(),
                },
                !from_replay,
            );
        }
        self.add_to_history(cell);
        self.request_redraw();
    }

    pub(super) fn on_context_compaction_started(
        &mut self,
        id: String,
        turn_id: String,
        elapsed: Duration,
    ) {
        if self
            .status_state
            .compaction
            .as_ref()
            .is_some_and(|active| active.id == id && active.turn_id == turn_id)
        {
            return;
        }
        self.flush_answer_stream_with_separator();
        let now = Instant::now();
        let started_at = now.checked_sub(elapsed).unwrap_or(now);
        self.status_state.compaction = Some(ActiveCompaction {
            id,
            turn_id,
            started_at,
            status_message: None,
        });
        self.bottom_pane.set_status_timer_origin(Some(started_at));
        self.bottom_pane.ensure_status_indicator();
        self.set_status_header(COMPACTION_HEADER.to_string());
    }

    pub(super) fn clear_context_compaction(&mut self) {
        if self.status_state.compaction.take().is_some() {
            self.bottom_pane
                .set_status_timer_origin(/*started_at*/ None);
            self.set_status_header("Working".to_string());
        }
    }
}

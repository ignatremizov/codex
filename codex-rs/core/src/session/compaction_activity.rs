//! Recently published transcript activity, retained only for an enabled display summarizer.

use super::session::Session;
use crate::config::Config;
use crate::config::RemoteCompactionHandoffInput;
use crate::context_manager::ContextManager;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

#[path = "compaction_activity_projection.rs"]
mod projection;

#[cfg(test)]
#[path = "compaction_activity_tests.rs"]
mod tests;

const MAX_ROWS: usize = 64;
const MAX_BYTES: usize = 12 * 1024;
const MAX_REPLAY_RECORDS: usize = 1024;
const MAX_ROW_BYTES: usize = 768;

#[derive(Default)]
pub(super) struct CompactionActivity {
    buffer: Mutex<ActivityBuffer>,
    input: RemoteCompactionHandoffInput,
}

#[derive(Default)]
struct ActivityBuffer {
    rows: VecDeque<ActivityRow>,
    bytes: usize,
    sequence: u64,
}

struct ActivityRow {
    turn_id: String,
    item_id: String,
    text: Arc<str>,
    sequence: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct ActivityCutoff(u64);

#[derive(Default)]
pub(crate) struct CapturedCompactionActivity {
    pub(crate) snippets: Vec<Arc<str>>,
    pub(crate) cutoff: Option<ActivityCutoff>,
}

pub(crate) struct CompactionHistorySnapshot {
    pub(crate) model_history: ContextManager,
    pub(crate) activity: CapturedCompactionActivity,
}

impl CompactionActivity {
    pub(super) fn for_config(config: &Config) -> Option<Arc<Self>> {
        let input = config.remote_compaction_handoff_input;
        (config.remote_compaction_handoff_visible_only
            && crate::compact_handoff_summary::should_decode_remote_compaction_handoff(config)
            && (input.agent_messages || input.tool_results))
            .then(|| {
                Arc::new(Self {
                    buffer: Mutex::default(),
                    input,
                })
            })
    }

    fn includes(&self, event: &EventMsg) -> bool {
        let agent_activity = match event {
            EventMsg::SubAgentActivity(_) => true,
            EventMsg::ItemCompleted(event) => matches!(
                &event.item,
                TurnItem::CollabAgentToolCall(_)
                    | TurnItem::SubAgentActivity(_)
                    | TurnItem::UserAgentControl(_)
                    | TurnItem::AgentMessage(_)
            ),
            _ => false,
        };
        if agent_activity {
            self.input.agent_messages
        } else {
            self.input.tool_results
        }
    }

    pub(super) fn record(&self, turn_id: &str, event: &EventMsg) {
        if !self.includes(event) {
            return;
        }
        let Some((turn_id, item_id, text)) = projection::event(turn_id, event) else {
            return;
        };
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(turn_id, item_id, text);
    }

    pub(super) fn restore(&self, items: &[RolloutItem], restrict_to_thread: Option<ThreadId>) {
        // The caller supplies the already-loaded, fork-limited replay. A bounded tail may
        // lack the left side of a rollback, so stop at a marker instead of resurrecting
        // activity from the removed interval or doing a second unbounded history read.
        let mut retained = items
            .iter()
            .rev()
            .take(MAX_REPLAY_RECORDS)
            .take_while(|item| match item {
                RolloutItem::Compacted(item) => item.replacement_history_media_repair,
                RolloutItem::EventMsg {
                    event: EventMsg::ThreadRolledBack(_),
                    ..
                } => false,
                _ => true,
            })
            .filter_map(RolloutItem::event_msg)
            .filter(|event| self.includes(event))
            .filter(|event| {
                restrict_to_thread.is_none_or(|thread_id| {
                    matches!(
                        event, EventMsg::ItemCompleted(event) if event.thread_id == thread_id
                    )
                })
            })
            .filter_map(|event| projection::event("", event))
            .take(MAX_ROWS)
            .scan(0, |bytes, activity| {
                *bytes += activity.2.len();
                (*bytes <= MAX_BYTES).then_some(activity)
            })
            .collect::<Vec<_>>();
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        buffer.rows.clear();
        buffer.bytes = 0;
        // The bounded scan selected the newest rows first. Restore them in publication order.
        while let Some((turn_id, item_id, text)) = retained.pop() {
            buffer.push(turn_id, item_id, text);
        }
    }

    pub(super) fn clear(&self) {
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        buffer.rows.clear();
        buffer.bytes = 0;
    }

    pub(super) fn retire_through(&self, cutoff: ActivityCutoff) {
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(row) = buffer.rows.pop_front_if(|row| row.sequence <= cutoff.0) {
            buffer.bytes -= row.text.len();
        }
    }
}

impl ActivityBuffer {
    fn push(&mut self, turn_id: &str, item_id: &str, mut text: String) {
        // Reject unreasonably large identities rather than alias different events.
        if item_id.len() > 256 || turn_id.len() > 256 {
            return;
        }
        text.truncate(text.floor_char_boundary(MAX_ROW_BYTES));
        if text.is_empty()
            || self
                .rows
                .iter()
                .any(|row| row.turn_id == turn_id && row.item_id == item_id)
        {
            return;
        }
        self.bytes += text.len();
        self.sequence = self.sequence.saturating_add(1);
        self.rows.push_back(ActivityRow {
            turn_id: turn_id.to_owned(),
            item_id: item_id.to_owned(),
            text: Arc::from(text),
            sequence: self.sequence,
        });
        while self.rows.len() > MAX_ROWS || self.bytes > MAX_BYTES {
            if let Some(row) = self.rows.pop_front() {
                self.bytes -= row.text.len();
            }
        }
    }
}

impl Session {
    pub(crate) async fn capture_compaction_history(&self) -> CompactionHistorySnapshot {
        let state = self.state.lock().await;
        self.capture_compaction_history_from_state(&state.history)
    }

    pub(super) fn capture_compaction_history_from_state(
        &self,
        history: &ContextManager,
    ) -> CompactionHistorySnapshot {
        let activity = self.compaction_activity.as_ref().map_or_else(
            CapturedCompactionActivity::default,
            |activity| {
                let buffer = activity
                    .buffer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                CapturedCompactionActivity {
                    snippets: buffer
                        .rows
                        .iter()
                        .map(|row| Arc::clone(&row.text))
                        .collect(),
                    cutoff: Some(ActivityCutoff(buffer.sequence)),
                }
            },
        );
        CompactionHistorySnapshot {
            model_history: history.clone(),
            activity,
        }
    }
}

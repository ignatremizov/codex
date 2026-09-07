//! Canonical conversation publication and history-only transcript boundaries.

use super::Session;
use super::durable_context::PublicationBatch;
use super::turn_context::TurnContext;
use codex_history::RolloutItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RawResponseItemEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;

pub(super) enum ConversationBoundary {
    Existing,
    HistoryOnly,
    Prompt {
        presentation: Option<Box<codex_protocol::items::TurnItem>>,
    },
}

impl Session {
    pub(super) async fn conversation_publication_batch(
        &self,
        sub_id: &str,
        rollout: Vec<RolloutItem>,
        items: &[ResponseItem],
    ) -> PublicationBatch {
        let raw_event_guardian_thread_id = (self.services.analytics_events_client.is_enabled()
            && self.is_private_guardian_reviewer().await)
            .then_some(self.thread_id);
        PublicationBatch {
            rollout,
            persist_context: None,
            reply: None,
            events: items
                .iter()
                .map(|item| Event {
                    id: sub_id.to_owned(),
                    msg: EventMsg::RawResponseItem(RawResponseItemEvent { item: item.clone() }),
                })
                .collect(),
            raw_event_guardian_thread_id,
            trace_raw_acceptance: true,
            mark_memory_polluted: false,
        }
    }
}

impl ConversationBoundary {
    pub(super) fn wrap_rollout(
        &self,
        turn_context: &TurnContext,
        rollout_items: &mut Vec<RolloutItem>,
    ) {
        if matches!(self, Self::HistoryOnly) {
            rollout_items.insert(
                0,
                RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                    turn_attribution: None,
                    turn_id: turn_context.sub_id.clone(),
                    client_turn_id: None,
                    root_turn_id: None,
                    trace_id: None,
                    started_at: None,
                    model_context_window: None,
                    collaboration_mode_kind: Default::default(),
                    agent_queue: None,
                })),
            );
            rollout_items.push(RolloutItem::EventMsg(EventMsg::TurnComplete(
                TurnCompleteEvent {
                    root_turn_id: None,
                    turn_id: turn_context.sub_id.clone(),
                    client_turn_id: None,
                    last_agent_message: None,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                },
            )));
        }
    }
}

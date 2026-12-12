//! Stateless projection from canonical paginated rollout records to thread-history changes.
//!
//! This module is only for the paginated rollout format that persists canonical
//! `ItemCompleted(TurnItem)` records and identified inter-agent response items.

use codex_protocol::protocol::EventMsg;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;

use crate::protocol::thread_history::ThreadHistoryChangeSet;
use crate::protocol::thread_history::ThreadHistoryItemChange;
use crate::protocol::thread_history::ThreadHistoryTurnMetadata;
use crate::protocol::v2::ThreadItem;
use crate::protocol::v2::TurnError;
use crate::protocol::v2::TurnStatus;
use crate::protocol::v2::inter_agent_message_thread_item;

/// Project one durable rollout line without reconstructing earlier history.
///
/// Callers that replay a JSONL suffix should invoke it once per line, in ordinal order, so storage
/// can preserve the first and latest timestamps for repeated item snapshots independently.
pub fn project_rollout_line(line: &RolloutLine) -> ThreadHistoryChangeSet {
    match &line.item {
        RolloutItem::EventMsg {
            event: EventMsg::TurnStarted(event),
            ..
        } => ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: event.turn_id.clone(),
                root_turn_id: event.root_turn_id.clone(),
                client_turn_id: event.client_turn_id.clone(),
                status: TurnStatus::InProgress,
                error: None,
                started_at: event.started_at,
                completed_at: None,
                duration_ms: None,
            }],
            ..Default::default()
        },
        RolloutItem::EventMsg {
            event: EventMsg::TurnComplete(event),
            ..
        } => ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: event.turn_id.clone(),
                root_turn_id: event.root_turn_id.clone(),
                client_turn_id: event.client_turn_id.clone(),
                status: if event.error.is_some() {
                    TurnStatus::Failed
                } else {
                    TurnStatus::Completed
                },
                error: event.error.clone().map(TurnError::from),
                started_at: event.started_at,
                completed_at: event.completed_at,
                duration_ms: event.duration_ms,
            }],
            ..Default::default()
        },
        RolloutItem::EventMsg {
            event: EventMsg::TurnAborted(event),
            ..
        } => {
            let Some(turn_id) = event.turn_id.as_ref() else {
                return ThreadHistoryChangeSet::default();
            };
            ThreadHistoryChangeSet {
                changed_turns: vec![ThreadHistoryTurnMetadata {
                    turn_id: turn_id.clone(),
                    root_turn_id: event.root_turn_id.clone(),
                    client_turn_id: event.client_turn_id.clone(),
                    status: TurnStatus::Interrupted,
                    error: event.error.clone().map(TurnError::from),
                    started_at: event.started_at,
                    completed_at: event.completed_at,
                    duration_ms: event.duration_ms,
                }],
                ..Default::default()
            }
        }
        RolloutItem::EventMsg {
            event: EventMsg::ItemCompleted(event),
            ..
        } => {
            let changed_turns = matches!(
                &event.item,
                codex_protocol::items::TurnItem::UserAgentControl(control)
                    if control.id == event.turn_id
            ) || matches!(
                &event.item,
                codex_protocol::items::TurnItem::CommandExecution(command)
                    if command.source
                        == codex_protocol::protocol::ExecCommandSource::UserShell
                        && command.id == event.turn_id
            );
            let changed_turns = changed_turns
                .then(|| ThreadHistoryTurnMetadata {
                    turn_id: event.turn_id.clone(),
                    root_turn_id: None,
                    client_turn_id: None,
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                })
                .into_iter()
                .collect();
            ThreadHistoryChangeSet {
                changed_turns,
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: event.turn_id.clone(),
                    item: ThreadItem::from(event),
                }],
                ..Default::default()
            }
        }
        RolloutItem::EventMsg {
            event: EventMsg::ContextCompactionSummaryUpdated(event),
            ..
        } if !event.item.summary_pending => ThreadHistoryChangeSet {
            compaction_summary_updates: vec![ThreadHistoryItemChange {
                turn_id: event.turn_id.clone(),
                item: ThreadItem::from(event),
            }],
            ..Default::default()
        },
        RolloutItem::ResponseItem(item) => project_inter_agent_message(item),
        RolloutItem::InterAgentCommunication(communication) => {
            project_inter_agent_message(&communication.to_model_input_item())
        }
        RolloutItem::DynamicToolsUpdated { .. }
        | RolloutItem::SessionMeta(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::AgentResponseObservation(_)
        | RolloutItem::Compacted(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::TokenUsageRecord(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::RealtimeItem(_)
        | RolloutItem::RetainedContext(_)
        | RolloutItem::SecurityRiskScore(_)
        | RolloutItem::EventMsg { .. } => ThreadHistoryChangeSet::default(),
    }
}

fn project_inter_agent_message(
    item: &codex_protocol::models::ResponseItem,
) -> ThreadHistoryChangeSet {
    let Some(turn_id) = item.turn_id() else {
        return ThreadHistoryChangeSet::default();
    };
    // Paginated writers assign IDs at the durable history boundary. Truly idless inter-agent
    // records belong to non-paginated history and use the stateful builder's fallback IDs.
    let Some(item) = inter_agent_message_thread_item(item) else {
        return ThreadHistoryChangeSet::default();
    };
    ThreadHistoryChangeSet {
        changed_items: vec![ThreadHistoryItemChange {
            turn_id: turn_id.to_string(),
            item,
        }],
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "thread_history_projection_tests.rs"]
mod tests;

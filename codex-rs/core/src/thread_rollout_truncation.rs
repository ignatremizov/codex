//! Selects rollout prefixes and closes unfinished turns in forked history.
//!
//! In core, "user turns" are detected by scanning `ResponseItem::Message` items and
//! interpreting them via `event_mapping::parse_turn_item(...)`.

use crate::context_manager::is_instruction_turn_boundary;
use crate::event_mapping;
use crate::tasks::InterruptedTurnHistoryMarker;
use crate::tasks::interrupted_turn_history_marker;
use codex_app_server_protocol::ThreadHistoryBuilder;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::build_turns_from_rollout_items;
use codex_app_server_protocol::materialized_rollback_start;
use codex_history::InitialHistory;
use codex_history::RolloutItem;
use codex_history::exact_rollback_removed_items;
use codex_history::exact_rollback_retained_item;
use codex_history::latest_dynamic_tools;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use std::ops::Range;

pub(crate) fn initial_history_has_prior_user_turns(conversation_history: &InitialHistory) -> bool {
    let items = conversation_history.get_rollout_items();
    items
        .iter()
        .zip(exact_rollback_removed_items(items))
        .any(|(item, removed)| !removed && rollout_item_is_user_turn_boundary(item))
}

fn rollout_item_is_user_turn_boundary(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::ResponseItem(item) => is_instruction_turn_boundary(item),
        RolloutItem::Compacted(checkpoint) => checkpoint
            .replacement_history
            .iter()
            .flatten()
            .any(is_instruction_turn_boundary),
        RolloutItem::InterAgentCommunication(_) => true,
        _ => false,
    }
}

/// Return effective model-visible instruction boundary positions in a rollout.
///
/// Exact rollback markers remove boundaries at or after their persisted cutoff. Legacy markers
/// retain their historical count-from-the-end behavior.
pub(crate) fn instruction_positions_in_rollout(items: &[RolloutItem]) -> Vec<usize> {
    let mut instruction_positions = Vec::new();
    let mut pending_user_event_index = None;
    let exact_rollback_removals = exact_rollback_removed_items(items);
    for (idx, item) in items.iter().enumerate() {
        if exact_rollback_removals[idx] {
            pending_user_event_index = None;
            continue;
        }
        match item {
            RolloutItem::ResponseItem(item) if is_instruction_turn_boundary(item) => {
                let boundary_index = if matches!(
                    event_mapping::parse_turn_item(&item.item),
                    Some(TurnItem::UserMessage(_))
                ) {
                    pending_user_event_index.take().unwrap_or(idx)
                } else if matches!(&item.item, ResponseItem::AgentMessage { .. })
                    && idx.checked_sub(1).is_some_and(|previous_idx| {
                        !exact_rollback_removals[previous_idx]
                            && matches!(
                                items.get(previous_idx),
                                Some(RolloutItem::InterAgentCommunicationMetadata { .. })
                            )
                    })
                {
                    idx.saturating_sub(1)
                } else {
                    idx
                };
                instruction_positions.push(boundary_index);
            }
            RolloutItem::InterAgentCommunication(_) => {
                pending_user_event_index = None;
                instruction_positions.push(idx);
            }
            RolloutItem::EventMsg {
                event: EventMsg::UserMessage(_),
                ..
            } => {
                pending_user_event_index = Some(idx);
            }
            RolloutItem::EventMsg {
                event: EventMsg::ThreadRolledBack(rollback),
                ..
            } => {
                pending_user_event_index = None;
                if rollback.rollback_start_index.is_none() {
                    let num_turns = usize::try_from(rollback.num_turns).unwrap_or(usize::MAX);
                    instruction_positions
                        .truncate(instruction_positions.len().saturating_sub(num_turns));
                }
            }
            RolloutItem::EventMsg {
                event: EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_),
                ..
            } => {
                pending_user_event_index = None;
            }
            _ => {}
        }
    }
    instruction_positions
}

/// Return the indices of user message boundaries in a rollout.
///
/// A user message boundary is a `RolloutItem::ResponseItem(ResponseItem::Message { .. })`
/// whose parsed turn item is `TurnItem::UserMessage`.
///
/// Rollouts can contain `ThreadRolledBack` markers. Those markers indicate that the
/// last N user turns were removed from the effective thread history; we apply them here so
/// indexing uses the post-rollback history rather than the raw stream.
fn user_message_positions_in_rollout(items: &[RolloutItem]) -> Vec<usize> {
    let mut user_positions = Vec::new();
    let exact_rollback_removals = exact_rollback_removed_items(items);
    for (idx, item) in items.iter().enumerate() {
        if exact_rollback_removals[idx] {
            continue;
        }
        match item {
            RolloutItem::ResponseItem(item)
                if !item
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.realtime_session_end_input)
                    && matches!(&item.item, ResponseItem::Message { .. })
                    && matches!(
                        event_mapping::parse_turn_item(&item.item),
                        Some(TurnItem::UserMessage(_))
                    ) =>
            {
                user_positions.push(idx);
            }
            RolloutItem::EventMsg {
                event: EventMsg::ThreadRolledBack(rollback),
                ..
            } if rollback.rollback_start_index.is_none() => {
                let num_turns = usize::try_from(rollback.num_turns).unwrap_or(usize::MAX);
                user_positions.truncate(user_positions.len().saturating_sub(num_turns));
            }
            _ => {}
        }
    }
    user_positions
}

/// Return the indices of fork-turn boundaries in a rollout.
///
/// A fork-turn boundary is either:
/// - a real user message boundary, or
/// - an inter-agent communication whose `trigger_turn` is `true`, or
/// - a legacy assistant inter-agent envelope with the same flag.
///
/// Like `user_message_positions_in_rollout`, this applies `ThreadRolledBack` markers so indexing
/// reflects the effective post-rollback history. Rollback counts instruction turns, so a rollback
/// removes the stale suffix starting at the earliest rolled-back instruction-turn boundary instead
/// of simply truncating the mixed fork-boundary list.
pub(crate) fn fork_turn_positions_in_rollout(items: &[RolloutItem]) -> Vec<usize> {
    let mut rollback_turn_positions = Vec::new();
    let mut fork_turn_positions = Vec::new();
    let exact_rollback_removals = exact_rollback_removed_items(items);
    for (idx, item) in items.iter().enumerate() {
        if exact_rollback_removals[idx] {
            continue;
        }
        match item {
            RolloutItem::ResponseItem(item) => {
                let has_delivery_metadata = matches!(&item.item, ResponseItem::AgentMessage { .. })
                    && idx.checked_sub(1).is_some_and(|previous_idx| {
                        matches!(
                            items.get(previous_idx),
                            Some(RolloutItem::InterAgentCommunicationMetadata { .. })
                        )
                    });
                if is_instruction_turn_boundary(item) && !has_delivery_metadata {
                    rollback_turn_positions.push(idx);
                }
                if (is_instruction_turn_boundary(item)
                    && matches!(
                        event_mapping::parse_turn_item(&item.item),
                        Some(TurnItem::UserMessage(_))
                    ))
                    || matches!(&item.item, ResponseItem::Message { role, content, .. }
                    if role == "assistant"
                        && InterAgentCommunication::from_message_content(content)
                            .is_some_and(|communication| communication.trigger_turn))
                {
                    fork_turn_positions.push(idx);
                }
            }
            RolloutItem::InterAgentCommunication(communication) => {
                rollback_turn_positions.push(idx);
                if communication.trigger_turn {
                    fork_turn_positions.push(idx);
                }
            }
            RolloutItem::InterAgentCommunicationMetadata { trigger_turn } => {
                rollback_turn_positions.push(idx);
                if *trigger_turn {
                    fork_turn_positions.push(idx);
                }
            }
            RolloutItem::AgentResponseObservation(_) => {}
            RolloutItem::EventMsg {
                event: EventMsg::ThreadRolledBack(rollback),
                ..
            } => {
                if rollback.rollback_start_index.is_some() {
                    continue;
                }
                let num_turns = usize::try_from(rollback.num_turns).unwrap_or(usize::MAX);
                if num_turns == 0 {
                    continue;
                }
                let Some(rollback_start_idx) = rollback_turn_positions
                    .len()
                    .checked_sub(num_turns)
                    .map(|rollback_start| rollback_turn_positions[rollback_start])
                    .or_else(|| rollback_turn_positions.first().copied())
                else {
                    continue;
                };
                rollback_turn_positions.retain(|position| *position < rollback_start_idx);
                fork_turn_positions.retain(|position| *position < rollback_start_idx);
            }
            _ => {}
        }
    }
    fork_turn_positions
}

/// Cut before user message `n`. If it is out of range, omit only the unfinished turn.
pub(crate) fn fork_prefix_len(items: &[RolloutItem], n: usize) -> usize {
    user_message_positions_in_rollout(items)
        .get(n)
        .copied()
        .or_else(|| unfinished_turn(items).map(|turn| turn.start_index))
        .unwrap_or(items.len())
}

pub(crate) struct UnfinishedTurn {
    start_index: usize,
    turn_id: Option<String>,
    client_turn_id: Option<String>,
    root_turn_id: Option<String>,
    started_at: Option<i64>,
}

impl UnfinishedTurn {
    /// Close this turn in the fork's copy, writing the optional model-visible marker first.
    pub(crate) fn close(self, items: &mut Vec<RolloutItem>, marker: InterruptedTurnHistoryMarker) {
        if let Some(marker) = interrupted_turn_history_marker(marker, /*cause*/ None) {
            items.push(RolloutItem::ResponseItem(marker.into()));
        }
        items.push(RolloutItem::EventMsg(EventMsg::TurnAborted(
            TurnAbortedEvent {
                root_turn_id: self.root_turn_id,
                turn_id: self.turn_id,
                client_turn_id: self.client_turn_id,
                reason: TurnAbortReason::Interrupted,
                error: None,
                started_at: self.started_at,
                completed_at: None,
                duration_ms: None,
            },
        )));
    }
}

pub(crate) fn unfinished_turn(items: &[RolloutItem]) -> Option<UnfinishedTurn> {
    let mut builder = ThreadHistoryBuilder::new();
    let removed = exact_rollback_removed_items(items);
    for (item, removed) in items.iter().zip(&removed) {
        if *removed {
            builder.skip_rollout_item();
        } else {
            builder.handle_rollout_item(item);
        }
    }
    if let Some(turn_id) = builder.active_turn_id_if_explicit() {
        let metadata = builder.active_turn_metadata_snapshot()?;
        if metadata.status != TurnStatus::InProgress {
            return None;
        }
        return Some(UnfinishedTurn {
            start_index: builder.active_turn_start_index()?,
            turn_id: Some(turn_id),
            client_turn_id: metadata.client_turn_id,
            root_turn_id: metadata.root_turn_id,
            started_at: metadata.started_at,
        });
    }

    // Legacy histories can start with a user message and have no persisted turn ID.
    let start_index = user_message_positions_in_rollout(items).last().copied()?;
    if items[start_index + 1..]
        .iter()
        .zip(&removed[start_index + 1..])
        .any(|(item, removed)| {
            !removed
                && matches!(
                    item.event_msg(),
                    Some(EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
                )
        })
    {
        return None;
    }
    Some(UnfinishedTurn {
        start_index,
        turn_id: None,
        client_turn_id: None,
        root_turn_id: None,
        started_at: None,
    })
}

/// Return a rollout prefix ending after the requested persisted terminal turn.
///
/// The turn must still be present in the effective post-rollback history and
/// must have an explicit persisted TurnStarted boundary. Synthetic IDs
/// generated while projecting legacy rollouts are intentionally unsupported
/// because they do not provide a stable raw rollout boundary for a fork.
pub fn truncate_rollout_after_turn_id(
    items: Vec<RolloutItem>,
    last_turn_id: &str,
) -> CodexResult<Vec<RolloutItem>> {
    let turns = build_turns_from_rollout_items(&items);
    let turn = turns
        .iter()
        .find(|turn| turn.id == last_turn_id)
        .ok_or_else(|| {
            CodexErr::InvalidRequest(format!(
                "lastTurnId '{last_turn_id}' was not found in the source thread"
            ))
        })?;

    let exact_rollback_removals = exact_rollback_removed_items(&items);
    let target_start_index = items
        .iter()
        .enumerate()
        .find_map(|(index, item)| {
            (!exact_rollback_removals[index]
                && matches!(
                item,
                RolloutItem::EventMsg { event: EventMsg::TurnStarted(event), .. }
                    if event.turn_id == last_turn_id
                ))
            .then_some(index)
        })
        .ok_or_else(|| {
            CodexErr::InvalidRequest(format!(
                "lastTurnId '{last_turn_id}' is not a persisted canonical turn in the source thread"
            ))
        })?;

    if matches!(turn.status, TurnStatus::InProgress) {
        return Err(CodexErr::InvalidRequest(format!(
            "lastTurnId '{last_turn_id}' identifies an in-progress turn"
        )));
    }

    let cut_index = items
        .iter()
        .enumerate()
        .skip(target_start_index.saturating_add(1))
        .find_map(|(index, item)| {
            (!exact_rollback_removals[index]
                && matches!(
                    item,
                    RolloutItem::EventMsg {
                        event: EventMsg::TurnStarted(_),
                        ..
                    }
                ))
            .then_some(index)
        })
        .unwrap_or(items.len());
    Ok(exact_rollback_filtered_range(items, 0..cut_index))
}

/// Return a rollout prefix ending immediately before the requested persisted turn.
pub fn truncate_rollout_before_turn_id(
    items: Vec<RolloutItem>,
    before_turn_id: &str,
    before_item_id: Option<&str>,
) -> CodexResult<Vec<RolloutItem>> {
    if let Some(item_id) = before_item_id {
        let turns = build_turns_from_rollout_items(&items);
        let mut matches = turns
            .iter()
            .enumerate()
            .filter(|(_, turn)| turn.id == before_turn_id);
        let selected = matches.next().map(|(index, _)| index);
        if matches.next().is_some() {
            return Err(CodexErr::InvalidRequest(
                "selected fork prompt identity is ambiguous".to_string(),
            ));
        }
        let boundary = selected
            .and_then(|index| u32::try_from(turns.len() - index).ok())
            .and_then(|count| materialized_rollback_start(&items, count, Some(item_id)))
            .ok_or_else(|| {
                CodexErr::InvalidRequest(format!(
                    "user-message item {item_id} was not found in turn {before_turn_id}"
                ))
            })?;
        return Ok(exact_rollback_filtered_range(
            items,
            0..boundary.rollout_index,
        ));
    }
    let cut_index = items.iter().position(|item| {
        matches!(
            item,
            RolloutItem::EventMsg { event: EventMsg::TurnStarted(event), .. }
                if event.turn_id == before_turn_id
        )
    });

    let Some(cut_index) = cut_index else {
        // Older rollouts can expose generated turn IDs without a TurnStarted item to fork at.
        if build_turns_from_rollout_items(&items)
            .iter()
            .any(|turn| turn.id == before_turn_id)
        {
            return Err(CodexErr::InvalidRequest(format!(
                "beforeTurnId '{before_turn_id}' is not a persisted canonical turn in the source thread"
            )));
        }

        return Err(CodexErr::InvalidRequest(format!(
            "beforeTurnId '{before_turn_id}' was not found in the source thread"
        )));
    };

    // A persisted turn boundary proves the turn exists unless a later rollback removes it.
    let exact_rollback_removals = exact_rollback_removed_items(&items);
    if exact_rollback_removals[cut_index]
        || (items[cut_index + 1..].iter().any(|item| {
            matches!(
                item,
                RolloutItem::EventMsg {
                    event: EventMsg::ThreadRolledBack(_),
                    ..
                }
            )
        }) && !build_turns_from_rollout_items(&items)
            .iter()
            .any(|turn| turn.id == before_turn_id))
    {
        return Err(CodexErr::InvalidRequest(format!(
            "beforeTurnId '{before_turn_id}' was not found in the source thread"
        )));
    }

    Ok(exact_rollback_filtered_range(items, 0..cut_index))
}

/// Keep up to `n_from_end` fork turns with boundaries after the latest surviving checkpoint.
/// A replacement can summarize or carry older context without provable turn boundaries.
pub(crate) fn truncate_rollout_to_last_n_fork_turns(
    items: Vec<RolloutItem>,
    n_from_end: usize,
) -> Vec<RolloutItem> {
    if n_from_end == 0 {
        return Vec::new();
    }

    let fork_turn_positions = fork_turn_positions_in_rollout(&items);
    if fork_turn_positions.is_empty() {
        return Vec::new();
    }

    let removed_items = exact_rollback_removed_items(&items);
    // Both replacement histories and older text-only compactions can replay material
    // from before the selected turns. Repairs that replace history have the same limit.
    let after_checkpoint = items
        .iter()
        .zip(&removed_items)
        .rposition(|(item, removed)| !*removed && matches!(item, RolloutItem::Compacted(_)))
        .map_or(0, |index| index + 1);
    let first_provable_turn =
        fork_turn_positions.partition_point(|index| *index < after_checkpoint);
    let provable_turns = &fork_turn_positions[first_provable_turn..];
    let keep_idx = provable_turns
        .get(provable_turns.len().saturating_sub(n_from_end))
        .copied()
        .unwrap_or(items.len());
    let canonical_header = items
        .iter()
        .enumerate()
        .find_map(|(index, item)| match item {
            RolloutItem::SessionMeta(meta) => Some((index, meta.meta.id)),
            _ => None,
        });
    let selected_catalog = latest_dynamic_tools(&items).and_then(|tools| {
        let thread_id = canonical_header
            .map(|(_, thread_id)| thread_id)
            .or_else(|| {
                items.iter().rev().find_map(|item| match item {
                    RolloutItem::DynamicToolsUpdated { thread_id, .. } => Some(*thread_id),
                    RolloutItem::Compacted(compacted) => compacted
                        .resume_metadata
                        .as_ref()?
                        .dynamic_tools
                        .as_ref()
                        .map(|snapshot| snapshot.thread_id),
                    _ => None,
                })
            })?;
        Some((thread_id, tools.to_vec()))
    });

    let mut suffix: Vec<_> = items
        .into_iter()
        .zip(removed_items)
        .enumerate()
        .skip(keep_idx)
        .filter_map(|(index, (item, removed))| {
            // Any checkpoint after the cutoff was rolled back. Project its independent
            // catalog before applying the canonical owner's filter.
            let item = exact_rollback_retained_item(item, removed)?;
            let keep = match &item {
                // A dropped header must not restore parent startup instructions or capability roots.
                // Later inherited headers must not become the authority for this source's catalog.
                RolloutItem::SessionMeta(_) => {
                    canonical_header.is_some_and(|(header_index, _)| header_index == index)
                }
                RolloutItem::DynamicToolsUpdated { thread_id, .. } => canonical_header
                    .is_none_or(|(_, source_thread_id)| source_thread_id == *thread_id),
                _ => true,
            };
            keep.then_some(item)
        })
        .collect();
    // Carry only the selected catalog, including an explicit clear, when its original record was
    // outside the retained turns. This leaves the retained model context and startup policy intact.
    if let Some((thread_id, tools)) = selected_catalog
        && latest_dynamic_tools(&suffix) != Some(tools.as_slice())
    {
        suffix.push(RolloutItem::DynamicToolsUpdated { thread_id, tools });
    }
    suffix
}

pub(crate) fn exact_rollback_filtered_range(
    items: Vec<RolloutItem>,
    range: Range<usize>,
) -> Vec<RolloutItem> {
    // Decide removals in the original stream before selecting a range or projecting a removed
    // checkpoint into its independent thread-owned catalog metadata.
    let removed_items = exact_rollback_removed_items(&items);
    items
        .into_iter()
        .zip(removed_items)
        .skip(range.start)
        .take(range.end.saturating_sub(range.start))
        .filter_map(|(item, removed)| exact_rollback_retained_item(item, removed))
        .collect()
}

#[cfg(test)]
#[path = "thread_rollout_truncation_tests.rs"]
mod tests;

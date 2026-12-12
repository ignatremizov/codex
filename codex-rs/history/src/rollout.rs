use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::ResponseItemId;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::is_sub_agent_completion_context_response_item_id;

use crate::ResponseItemEnvelope;
use crate::RolloutItem;

/// Computes the cumulative mask of raw rollout records removed by exact rollback markers.
///
/// Exact ranges are absolute positions in the decoded canonical rollout. Overlapping ranges are
/// unioned: a later rollback never resurrects records removed by an earlier one. Callers that
/// need exact semantics must retain a decoded canonical vector and its source-position mapping;
/// normalized or concatenated history is not a valid coordinate space.
/// Trusted completion artifacts are out-of-band deliveries, retained independently of the
/// enclosing user turn. Wait items qualify only with explicit terminal presentation ownership.
pub fn exact_rollback_removed_items(items: &[RolloutItem]) -> Vec<bool> {
    exact_rollback_removed_items_impl(items, None)
}

/// Computes exact rollback retention using full-envelope proofs from original physical records.
///
/// The caller must capture these proofs before filtering or projecting records, breaking
/// adjacency at every skipped source record and lineage boundary. This entry point is for
/// readers whose canonical index vector omits physical records: rebuilding proof from that
/// vector could manufacture metadata/response adjacency. Catalog retention and rollback cutoff
/// indices remain independent of these delivery proofs.
pub fn exact_rollback_removed_items_with_context_proofs(
    items: &[RolloutItem],
    proofs: &HashMap<ResponseItemId, ResponseItemEnvelope>,
) -> Vec<bool> {
    exact_rollback_removed_items_impl(items, Some(proofs))
}

fn exact_rollback_removed_items_impl(
    items: &[RolloutItem],
    context_proofs: Option<&HashMap<ResponseItemId, ResponseItemEnvelope>>,
) -> Vec<bool> {
    let mut ranges = Vec::new();
    for (marker_index, item) in items.iter().enumerate() {
        let Some(EventMsg::ThreadRolledBack(rollback)) = item.event_msg() else {
            continue;
        };
        let Some(start_index) = rollback
            .rollback_start_index
            .and_then(|index| usize::try_from(index).ok())
            .filter(|start_index| *start_index < marker_index)
        else {
            continue;
        };
        ranges.push((start_index, marker_index + 1));
    }

    let mut removed = vec![false; items.len()];
    if ranges.is_empty() {
        return removed;
    }
    ranges.sort_unstable();
    let mut covered_until = 0;
    for (start, end) in ranges {
        if end > covered_until {
            removed[start.max(covered_until)..end].fill(true);
            covered_until = end;
        }
    }

    // Keep terminal evidence for a surviving explicit turn. This prevents replay from reviving
    // the retained prefix as an in-progress turn when a rollback cuts through that turn.
    let mut turn_starts = HashMap::new();
    let mut active_turn_start = None;
    for (index, item) in items.iter().enumerate() {
        match item {
            // Catalog replacements belong to the thread, not to an instruction turn.
            RolloutItem::DynamicToolsUpdated { .. } => removed[index] = false,
            RolloutItem::EventMsg {
                event: EventMsg::TurnStarted(event),
                ..
            } => {
                turn_starts.insert(event.turn_id.as_str(), index);
                active_turn_start = Some((event.turn_id.as_str(), index));
            }
            RolloutItem::EventMsg {
                event: EventMsg::TurnComplete(event),
                ..
            } => {
                if let Some(start_index) = turn_starts.remove(event.turn_id.as_str()) {
                    if !removed[start_index] {
                        removed[index] = false;
                    }
                    if active_turn_start.is_some_and(|(_, active)| active == start_index) {
                        active_turn_start = None;
                    }
                }
            }
            RolloutItem::EventMsg {
                event: EventMsg::TurnAborted(event),
                ..
            } => {
                let start = match event.turn_id.as_deref() {
                    Some(turn_id) => turn_starts.remove(turn_id),
                    None => active_turn_start.and_then(|(turn_id, _)| turn_starts.remove(turn_id)),
                };
                if let Some(start_index) = start {
                    if !removed[start_index] {
                        removed[index] = false;
                    }
                    if active_turn_start.is_some_and(|(_, active)| active == start_index) {
                        active_turn_start = None;
                    }
                }
            }
            _ => {}
        }
    }

    // Subagent completion context and presentation are out-of-band arrivals, not output owned by
    // the user turn whose raw range happens to contain them. Once accepted and durably appended,
    // later exact rollback must not erase them. Preserve inter-agent delivery metadata immediately
    // preceding a committed response item as part of the same durable pair.
    // A compaction display update belongs to its original item, not the turn
    // during which the decoder happened to return.
    let mut pending_compactions = HashSet::new();
    let tasks = context_proofs
        .is_none()
        .then(|| crate::committed_user_agent_task_contexts(items));
    for index in 0..items.len() {
        match items[index].event_msg() {
            Some(EventMsg::ItemCompleted(ItemCompletedEvent {
                turn_id,
                item: TurnItem::ContextCompaction(item),
                ..
            })) if !removed[index] && item.summary_pending => {
                pending_compactions.insert((turn_id, &item.id));
            }
            Some(EventMsg::ContextCompactionSummaryUpdated(event)) => {
                removed[index] = event.item.summary_pending
                    || !pending_compactions.remove(&(&event.turn_id, &event.item.id));
            }
            _ => {}
        }
        let retained_artifact = match (&items[index], context_proofs) {
            (RolloutItem::ResponseItem(item), Some(proofs)) => {
                item.id().and_then(|id| proofs.get(id)) == Some(item)
            }
            _ => {
                let trusted_task = matches!(&items[index], RolloutItem::ResponseItem(item)
                    if item.id().and_then(|id| tasks.as_ref()?.get(id))
                        .is_some_and(|task| task.item == *item));
                trusted_task || is_sub_agent_completion_artifact(items, index)
            }
        };
        if !removed[index] || !retained_artifact {
            continue;
        }
        removed[index] = false;
        if matches!(&items[index], RolloutItem::ResponseItem(_))
            && matches!(
                index.checked_sub(1).and_then(|index| items.get(index)),
                Some(RolloutItem::InterAgentCommunicationMetadata { .. })
            )
        {
            removed[index - 1] = false;
        }
    }
    removed
}

fn is_sub_agent_completion_artifact(items: &[RolloutItem], index: usize) -> bool {
    match &items[index] {
        RolloutItem::ResponseItem(item) => {
            if crate::persistent_agent_reply_route_source(item).is_some() {
                return true;
            }
            let Some(response_item_id) = item.id() else {
                return false;
            };
            let reserved_completion_context =
                is_sub_agent_completion_context_response_item_id(response_item_id.as_str())
                    && matches!(
                        index.checked_sub(1).and_then(|index| items.get(index)),
                        Some(RolloutItem::InterAgentCommunicationMetadata { .. })
                    );
            reserved_completion_context || is_committed_observed_response(items, index)
        }
        // Pending and committed snapshots are model-hidden audit records. Retaining one is
        // neither permission to activate a watcher nor evidence of an acknowledged delivery.
        RolloutItem::AgentResponseObservation(_) => true,
        RolloutItem::EventMsg {
            event: EventMsg::ItemCompleted(event),
            ..
        } => {
            event.item.is_sub_agent_completion_presentation()
                || matches!(event.item, TurnItem::UserAgentControl(_))
        }
        RolloutItem::SessionMeta(_)
        | RolloutItem::InterAgentCommunication(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::DynamicToolsUpdated { .. }
        | RolloutItem::Compacted(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::TokenUsageRecord(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::SecurityRiskScore(_)
        | RolloutItem::RetainedContext(_)
        | RolloutItem::RealtimeItem(_)
        | RolloutItem::EventMsg { .. } => false,
    }
}

/// Recognizes an observed response's canonical envelope in an unfiltered raw rollout segment.
///
/// Metadata must immediately precede the attributed response, and its committed identity must
/// occur in the contiguous following observation snapshots. This permits audit replay and
/// deduplication only: readable records do not certify a failed writer barrier or activate a
/// live subscription. Callers must separately reject conflicting payloads for the same identity.
pub fn is_committed_observed_response(items: &[RolloutItem], index: usize) -> bool {
    let Some(RolloutItem::ResponseItem(item)) = items.get(index) else {
        return false;
    };
    let ResponseItem::AgentMessage { id: Some(id), .. } = &item.item else {
        return false;
    };
    id.as_str().starts_with("amsg_")
        && matches!(
            index.checked_sub(1).and_then(|index| items.get(index)),
            Some(RolloutItem::InterAgentCommunicationMetadata { .. })
        )
        && items
            .iter()
            .skip(index.saturating_add(1))
            .take_while(|item| matches!(item, RolloutItem::AgentResponseObservation(_)))
            .any(|item| {
                matches!(
                    item,
                    RolloutItem::AgentResponseObservation(observation)
                        if observation.committed_delivery_response_item_ids.contains(id)
                )
            })
}

/// Projects one item after its removal decision was made in the original rollout coordinates.
///
/// A removed checkpoint may be the only durable catalog snapshot. Keep that thread metadata at
/// the same chronological position without restoring the checkpoint's removed model context.
/// Callers must compute raw masks, proofs, and range boundaries before applying this projection.
pub fn exact_rollback_retained_item(item: RolloutItem, removed: bool) -> Option<RolloutItem> {
    if !removed {
        return Some(item);
    }
    let RolloutItem::Compacted(compacted) = item else {
        return None;
    };
    let snapshot = compacted.resume_metadata?.dynamic_tools?;
    Some(RolloutItem::DynamicToolsUpdated {
        thread_id: snapshot.thread_id,
        tools: snapshot.tools,
    })
}

/// Returns the effective rollout with exact rollback ranges and marker records removed.
///
/// Compute masks and cutoffs in original coordinates before this projection preserves removed
/// checkpoint catalogs as thread metadata without restoring their model-visible context.
pub fn rollout_without_exact_rollback_ranges(items: &[RolloutItem]) -> Vec<RolloutItem> {
    items
        .iter()
        .zip(exact_rollback_removed_items(items))
        .filter_map(|(item, removed)| exact_rollback_retained_item(item.clone(), removed))
        .collect()
}

#[cfg(test)]
#[path = "rollout_tests.rs"]
mod tests;

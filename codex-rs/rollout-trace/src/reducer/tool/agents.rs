use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_protocol::ResponseItemId;
use codex_protocol::protocol::CollabAgentInteractionBeginEvent;
use codex_protocol::protocol::CollabAgentInteractionEndEvent;
use codex_protocol::protocol::CollabAgentSpawnEndEvent;
use codex_protocol::protocol::CollabCloseBeginEvent;
use codex_protocol::protocol::CollabCloseEndEvent;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::SubAgentActivityEvent;
use codex_protocol::protocol::SubAgentActivityKind;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::btree_map::Entry;

use super::super::TraceReducer;
use crate::model::AgentThreadId;
use crate::model::ConversationItem;
use crate::model::ConversationItemId;
use crate::model::ConversationItemKind;
use crate::model::ConversationPart;
use crate::model::ConversationRole;
use crate::model::InteractionEdge;
use crate::model::InteractionEdgeKind;
use crate::model::ProducerRef;
use crate::model::ToolCallId;
use crate::model::ToolCallKind;
use crate::model::TraceAnchor;
use crate::payload::RawPayloadRef;

/// A legacy collaboration event or an automatic child result awaiting its recipient item.
pub(in crate::reducer) struct PendingAgentInteractionEdge {
    pub(in crate::reducer) edge_id: String,
    pub(in crate::reducer) kind: InteractionEdgeKind,
    pub(in crate::reducer) source: TraceAnchor,
    pub(in crate::reducer) target_thread_id: String,
    pub(in crate::reducer) message_author: String,
    /// User-facing audit content retained while this pending edge is merged.
    pub(in crate::reducer) message_content: String,
    /// True when `message_content` is only a fallback copy of the transport content.
    pub(in crate::reducer) message_content_from_delivery_match: bool,
    /// Transport content used to correlate the sender-side tool with receiver-side history.
    pub(in crate::reducer) delivery_match_content: String,
    /// Spawn-only fallback for children that fail before their task message is model-visible.
    pub(in crate::reducer) unresolved_spawn_thread_id: Option<String>,
    pub(in crate::reducer) started_at_unix_ms: i64,
    pub(in crate::reducer) ended_at_unix_ms: Option<i64>,
    pub(in crate::reducer) carried_raw_payload_ids: Vec<String>,
}

/// Typed reducer input for a multi-agent v2 child completion notification.
///
/// Child results are observed outside the normal tool lifecycle, but they still
/// carry a parent-thread notification. This wrapper keeps the dispatcher from
/// passing a positional bundle of thread and turn ids.
pub(in crate::reducer) struct ObservedAgentResultEdge {
    pub(in crate::reducer) wall_time_unix_ms: i64,
    pub(in crate::reducer) edge_id: String,
    pub(in crate::reducer) child_thread_id: String,
    pub(in crate::reducer) child_codex_turn_id: String,
    pub(in crate::reducer) parent_thread_id: String,
    pub(in crate::reducer) message: String,
    pub(in crate::reducer) carried_payload: Option<RawPayloadRef>,
}

/// Sender completion and recipient history can arrive in either order.
pub(in crate::reducer) struct NativeToolDelivery {
    receiver_thread_id: AgentThreadId,
    activity_at_unix_ms: Option<i64>,
    wire_item_id: Option<ResponseItemId>,
}

struct InterAgentMessageFields {
    author_agent_path: String,
    recipient_agent_path: String,
    delivery_match_content: String,
    delivery_match_alternate_content: Option<String>,
    audit_content: Option<String>,
}

struct InterAgentMessageItem {
    thread_id: String,
    author_agent_path: String,
    delivery_match_content: String,
    delivery_match_alternate_content: Option<String>,
    audit_content: Option<String>,
}

struct InterAgentMessageTarget {
    item_id: ConversationItemId,
    audit_content: Option<String>,
}

/// Builds the stable edge id for the spawn relationship between two threads.
pub(in crate::reducer) fn spawn_edge_id(parent_thread_id: &str, child_thread_id: &str) -> String {
    format!("edge:spawn:{parent_thread_id}:{child_thread_id}")
}

impl TraceReducer {
    /// Starts a multi-agent edge from a runtime begin payload, when the tool kind supports one.
    pub(super) fn start_agent_interaction_from_runtime(
        &mut self,
        tool_call_id: &ToolCallId,
        runtime_payload: &RawPayloadRef,
    ) -> Result<()> {
        if !runtime_payload.is_complete() {
            return Ok(());
        }
        let kind = self
            .rollout
            .tool_calls
            .get(tool_call_id)
            .with_context(|| format!("agent edge referenced unknown tool call {tool_call_id}"))?
            .kind
            .clone();
        match kind {
            ToolCallKind::AssignAgentTask => {
                let payload: CollabAgentInteractionBeginEvent =
                    serde_json::from_value(self.payload_reader.read_json(runtime_payload)?)?;
                self.queue_message_agent_interaction(
                    tool_call_id,
                    InteractionEdgeKind::AssignAgentTask,
                    payload.receiver_thread_id.to_string(),
                    payload.prompt,
                    /*ended_at_unix_ms*/ None,
                )
            }
            ToolCallKind::SendMessage => {
                let payload: CollabAgentInteractionBeginEvent =
                    serde_json::from_value(self.payload_reader.read_json(runtime_payload)?)?;
                self.queue_message_agent_interaction(
                    tool_call_id,
                    InteractionEdgeKind::SendMessage,
                    payload.receiver_thread_id.to_string(),
                    payload.prompt,
                    /*ended_at_unix_ms*/ None,
                )
            }
            ToolCallKind::CloseAgent => {
                let payload: CollabCloseBeginEvent =
                    serde_json::from_value(self.payload_reader.read_json(runtime_payload)?)?;
                self.upsert_close_agent_interaction(
                    tool_call_id,
                    payload.receiver_thread_id.to_string(),
                    /*ended_at_unix_ms*/ None,
                )
            }
            ToolCallKind::ExecCommand
            | ToolCallKind::WriteStdin
            | ToolCallKind::ApplyPatch
            | ToolCallKind::Mcp { .. }
            | ToolCallKind::Web
            | ToolCallKind::ImageGeneration
            | ToolCallKind::SpawnAgent
            | ToolCallKind::WaitAgent
            | ToolCallKind::Other { .. } => Ok(()),
        }
    }

    /// Ends or enriches a multi-agent edge from a runtime end payload.
    pub(super) fn end_agent_interaction_from_runtime(
        &mut self,
        wall_time_unix_ms: i64,
        tool_call_id: &ToolCallId,
        runtime_payload: &RawPayloadRef,
    ) -> Result<()> {
        let kind = self.rollout.tool_calls[tool_call_id].kind.clone();
        // MCP results are opaque evidence; they cannot describe agent interactions.
        if !runtime_payload.is_complete() || matches!(kind, ToolCallKind::Mcp { .. }) {
            return Ok(());
        }
        let runtime_payload_json = self.payload_reader.read_json(runtime_payload)?;
        if runtime_payload_json.get("agent_thread_id").is_some() {
            let payload: SubAgentActivityEvent = serde_json::from_value(runtime_payload_json)?;
            return self.end_sub_agent_activity(wall_time_unix_ms, tool_call_id, &kind, &payload);
        }
        match kind {
            ToolCallKind::SpawnAgent => {
                let payload: CollabAgentSpawnEndEvent =
                    serde_json::from_value(runtime_payload_json)?;
                self.end_spawn_agent_interaction(wall_time_unix_ms, tool_call_id, &payload)
            }
            ToolCallKind::AssignAgentTask => {
                let payload: CollabAgentInteractionEndEvent =
                    serde_json::from_value(runtime_payload_json)?;
                self.end_message_agent_interaction(
                    wall_time_unix_ms,
                    tool_call_id,
                    InteractionEdgeKind::AssignAgentTask,
                    &payload,
                )
            }
            ToolCallKind::SendMessage => {
                let payload: CollabAgentInteractionEndEvent =
                    serde_json::from_value(runtime_payload_json)?;
                self.end_message_agent_interaction(
                    wall_time_unix_ms,
                    tool_call_id,
                    InteractionEdgeKind::SendMessage,
                    &payload,
                )
            }
            ToolCallKind::CloseAgent => {
                let payload: CollabCloseEndEvent = serde_json::from_value(runtime_payload_json)?;
                self.upsert_close_agent_interaction(
                    tool_call_id,
                    payload.receiver_thread_id.to_string(),
                    Some(wall_time_unix_ms),
                )
            }
            ToolCallKind::ExecCommand
            | ToolCallKind::WriteStdin
            | ToolCallKind::ApplyPatch
            | ToolCallKind::Mcp { .. }
            | ToolCallKind::Web
            | ToolCallKind::ImageGeneration
            | ToolCallKind::WaitAgent
            | ToolCallKind::Other { .. } => Ok(()),
        }
    }

    fn end_sub_agent_activity(
        &mut self,
        wall_time_unix_ms: i64,
        tool_call_id: &ToolCallId,
        tool_kind: &ToolCallKind,
        payload: &SubAgentActivityEvent,
    ) -> Result<()> {
        let target_thread_id = payload.agent_thread_id.to_string();
        match (tool_kind, &payload.kind) {
            (ToolCallKind::SpawnAgent, SubAgentActivityKind::Started)
            | (
                ToolCallKind::AssignAgentTask | ToolCallKind::SendMessage,
                SubAgentActivityKind::Interacted,
            ) => {
                self.native_tool_delivery(tool_call_id.clone(), target_thread_id)?
                    .activity_at_unix_ms = Some(wall_time_unix_ms);
                Ok(())
            }
            (ToolCallKind::CloseAgent, SubAgentActivityKind::Interrupted) => self
                .upsert_close_agent_interaction(
                    tool_call_id,
                    target_thread_id,
                    Some(wall_time_unix_ms),
                ),
            (_, SubAgentActivityKind::Completed) => Ok(()),
            _ => bail!(
                "sub-agent activity {:?} does not match tool call kind {tool_kind:?}",
                payload.kind
            ),
        }
    }

    fn native_tool_delivery(
        &mut self,
        call_id: ToolCallId,
        receiver: AgentThreadId,
    ) -> Result<&mut NativeToolDelivery> {
        match self.native_tool_deliveries.entry(call_id) {
            Entry::Occupied(entry) if entry.get().receiver_thread_id != receiver => {
                bail!("conflicting recipients for tool {}", entry.key())
            }
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => Ok(entry.insert(NativeToolDelivery {
                receiver_thread_id: receiver,
                activity_at_unix_ms: None,
                wire_item_id: None,
            })),
        }
    }

    pub(in crate::reducer) fn record_agent_message_target(
        &mut self,
        call_id: ToolCallId,
        receiver: AgentThreadId,
        item_id: ResponseItemId,
    ) -> Result<()> {
        let delivery = self.native_tool_delivery(call_id, receiver)?;
        if delivery.wire_item_id.get_or_insert(item_id.clone()) != &item_id {
            bail!("one agent tool delivered different history items");
        }
        Ok(())
    }

    /// Collect the distinct graph items actually sent to each receiver's model. A reset
    /// can give the same Responses item a new graph ID. Repeated prompt prefixes reuse it.
    fn model_visible_deliveries(
        &self,
    ) -> BTreeMap<(AgentThreadId, ResponseItemId), Vec<ConversationItemId>> {
        let mut visible = BTreeMap::<_, Vec<_>>::new();
        let mut visited = HashSet::new();
        let mut requests: Vec<_> = self.rollout.inference_calls.values().collect();
        requests.sort_unstable_by_key(|call| call.execution.started_seq);
        for call in requests {
            for id in &call.request_item_ids {
                if !visited.insert((&call.thread_id, id)) {
                    continue;
                }
                let item = &self.rollout.conversation_items[id];
                if item.thread_id == call.thread_id
                    && item.agent_message.is_some()
                    && let Some(wire_id) = &item.responses_item_id
                {
                    visible
                        .entry((
                            call.thread_id.clone(),
                            ResponseItemId::from_server(wire_id.clone()),
                        ))
                        .or_default()
                        .push(id.clone());
                }
            }
        }
        visible
    }

    pub(in crate::reducer) fn finish_native_tool_deliveries(&mut self) -> Result<()> {
        if self.native_tool_deliveries.is_empty() {
            return Ok(());
        }
        let visible = self.model_visible_deliveries();
        for (call_id, delivery) in std::mem::take(&mut self.native_tool_deliveries) {
            let Some(tool) = self.rollout.tool_calls.get(&call_id) else {
                // Mail can survive shutdown and reach a recipient in a later recording.
                continue;
            };
            let receiver = delivery.receiver_thread_id;
            let (kind, edge_id) = match tool.kind {
                ToolCallKind::SpawnAgent => (
                    InteractionEdgeKind::SpawnAgent,
                    spawn_edge_id(&tool.thread_id, &receiver),
                ),
                ToolCallKind::AssignAgentTask => {
                    (InteractionEdgeKind::AssignAgentTask, tool_edge_id(&call_id))
                }
                ToolCallKind::SendMessage => {
                    (InteractionEdgeKind::SendMessage, tool_edge_id(&call_id))
                }
                _ => bail!("non-agent tool {call_id} supplied an agent delivery"),
            };
            // The successful tool identifies the recipient even when it never samples again.
            // Keep acceptance on the history item. Only actual receiver inputs enrich this edge.
            let mut message_content = tool
                .raw_invocation_payload_id
                .as_ref()
                .and_then(|id| self.rollout.raw_payloads.get(id))
                .map(|payload| self.payload_reader.read_json(payload))
                .transpose()?
                .as_ref()
                .and_then(invocation_audit_content);
            let mut carried_item_ids = Vec::new();
            if let Some(wire_id) = delivery.wire_item_id {
                let key = (receiver.clone(), wire_id);
                if let Some(receipt) = self.receivable_ids.get(&key) {
                    let item = self
                        .rollout
                        .conversation_items
                        .get_mut(&receipt.item_id)
                        .context("accepted agent message missing from conversation items")?;
                    if message_content.is_none() {
                        message_content = inter_agent_message_fields(item)
                            .and_then(|fields| fields.audit_content);
                    }
                    item.produced_by.push(ProducerRef::InteractionEdge {
                        edge_id: edge_id.clone(),
                    });
                }
                carried_item_ids = visible.get(&key).cloned().unwrap_or_default();
            }
            let target = match carried_item_ids.first() {
                Some(item_id) => TraceAnchor::ConversationItem {
                    item_id: item_id.clone(),
                },
                None => TraceAnchor::Thread {
                    thread_id: receiver,
                },
            };
            self.upsert_interaction_edge(InteractionEdge {
                edge_id,
                kind,
                source: TraceAnchor::ToolCall {
                    tool_call_id: call_id.clone(),
                },
                target,
                message_content,
                started_at_unix_ms: tool.execution.started_at_unix_ms,
                ended_at_unix_ms: delivery
                    .activity_at_unix_ms
                    .or(tool.execution.ended_at_unix_ms),
                carried_item_ids,
                carried_raw_payload_ids: self.agent_tool_payload_ids(&call_id)?,
            })?;
        }
        Ok(())
    }

    /// Adds the canonical tool result payload to an already reduced multi-agent edge.
    pub(super) fn attach_agent_interaction_tool_result(
        &mut self,
        tool_call_id: &ToolCallId,
        result_payload: Option<&RawPayloadRef>,
    ) -> Result<()> {
        let Some(result_payload) = result_payload else {
            return Ok(());
        };
        if let Some(edge) = self
            .rollout
            .interaction_edges
            .values_mut()
            .find(|edge| tool_call_source_matches(&edge.source, tool_call_id))
        {
            push_unique(
                &mut edge.carried_raw_payload_ids,
                &result_payload.raw_payload_id,
            );
            return Ok(());
        }

        // Agent delivery edges intentionally wait for the recipient-side
        // conversation item. Tool end can arrive before that item is
        // reduced, so preserve the response payload on the pending edge rather
        // than dropping evidence until the delivery materializes.
        if let Some(pending) = self
            .pending_agent_interaction_edges
            .iter_mut()
            .find(|pending| tool_call_source_matches(&pending.source, tool_call_id))
        {
            push_unique(
                &mut pending.carried_raw_payload_ids,
                &result_payload.raw_payload_id,
            );
        }
        Ok(())
    }

    fn end_spawn_agent_interaction(
        &mut self,
        wall_time_unix_ms: i64,
        tool_call_id: &ToolCallId,
        payload: &CollabAgentSpawnEndEvent,
    ) -> Result<()> {
        let Some(child_thread_id) = payload.new_thread_id else {
            return Ok(());
        };
        let tool_call = &self.rollout.tool_calls[tool_call_id];
        let child_thread_id = child_thread_id.to_string();
        let edge_id = spawn_edge_id(&payload.sender_thread_id.to_string(), &child_thread_id);
        let message_author = self.agent_path_for_thread(&tool_call.thread_id)?;

        self.queue_or_resolve_agent_interaction_edge(PendingAgentInteractionEdge {
            edge_id,
            kind: InteractionEdgeKind::SpawnAgent,
            source: TraceAnchor::ToolCall {
                tool_call_id: tool_call_id.clone(),
            },
            target_thread_id: child_thread_id.clone(),
            message_author,
            message_content: payload.prompt.clone(),
            message_content_from_delivery_match: false,
            delivery_match_content: payload.prompt.clone(),
            unresolved_spawn_thread_id: Some(child_thread_id),
            started_at_unix_ms: tool_call.execution.started_at_unix_ms,
            ended_at_unix_ms: Some(wall_time_unix_ms),
            carried_raw_payload_ids: self.agent_tool_payload_ids(tool_call_id)?,
        })
    }

    fn end_message_agent_interaction(
        &mut self,
        wall_time_unix_ms: i64,
        tool_call_id: &ToolCallId,
        edge_kind: InteractionEdgeKind,
        payload: &CollabAgentInteractionEndEvent,
    ) -> Result<()> {
        self.queue_message_agent_interaction(
            tool_call_id,
            edge_kind,
            payload.receiver_thread_id.to_string(),
            payload.prompt.clone(),
            Some(wall_time_unix_ms),
        )
    }

    fn queue_message_agent_interaction(
        &mut self,
        tool_call_id: &ToolCallId,
        kind: InteractionEdgeKind,
        target_thread_id: String,
        message_content: String,
        ended_at_unix_ms: Option<i64>,
    ) -> Result<()> {
        let tool_call = &self.rollout.tool_calls[tool_call_id];
        let message_author = self.agent_path_for_thread(&tool_call.thread_id)?;
        self.queue_or_resolve_agent_interaction_edge(PendingAgentInteractionEdge {
            edge_id: tool_edge_id(tool_call_id),
            kind,
            source: TraceAnchor::ToolCall {
                tool_call_id: tool_call_id.clone(),
            },
            target_thread_id,
            message_author,
            delivery_match_content: message_content.clone(),
            message_content,
            message_content_from_delivery_match: false,
            unresolved_spawn_thread_id: None,
            started_at_unix_ms: tool_call.execution.started_at_unix_ms,
            ended_at_unix_ms,
            carried_raw_payload_ids: self.agent_tool_payload_ids(tool_call_id)?,
        })
    }

    fn agent_tool_payload_ids(&self, tool_call_id: &ToolCallId) -> Result<Vec<String>> {
        let tool_call =
            self.rollout.tool_calls.get(tool_call_id).with_context(|| {
                format!("agent edge referenced unknown tool call {tool_call_id}")
            })?;
        let mut payload_ids = Vec::new();
        if let Some(payload_id) = &tool_call.raw_invocation_payload_id {
            push_unique(&mut payload_ids, payload_id);
        }
        for payload_id in &tool_call.raw_runtime_payload_ids {
            push_unique(&mut payload_ids, payload_id);
        }
        if let Some(payload_id) = &tool_call.raw_result_payload_id {
            push_unique(&mut payload_ids, payload_id);
        }
        Ok(payload_ids)
    }

    fn upsert_close_agent_interaction(
        &mut self,
        tool_call_id: &ToolCallId,
        target_thread_id: String,
        ended_at_unix_ms: Option<i64>,
    ) -> Result<()> {
        if !self.rollout.threads.contains_key(&target_thread_id) {
            // A failed close can name a thread that never participated in this
            // trace. Keep that evidence on the ToolCall raw payloads rather
            // than creating an anchor to a non-existent reduced object.
            return Ok(());
        }
        let started_at_unix_ms = self
            .rollout
            .tool_calls
            .get(tool_call_id)
            .with_context(|| format!("close edge referenced unknown tool call {tool_call_id}"))?
            .execution
            .started_at_unix_ms;
        let carried_raw_payload_ids = self.agent_tool_payload_ids(tool_call_id)?;
        self.upsert_interaction_edge(InteractionEdge {
            edge_id: tool_edge_id(tool_call_id),
            kind: InteractionEdgeKind::CloseAgent,
            source: TraceAnchor::ToolCall {
                tool_call_id: tool_call_id.clone(),
            },
            target: TraceAnchor::Thread {
                thread_id: target_thread_id,
            },
            message_content: None,
            started_at_unix_ms,
            ended_at_unix_ms,
            carried_item_ids: Vec::new(),
            carried_raw_payload_ids,
        })
    }

    /// Queues or resolves the edge from a child completion to its parent notification.
    pub(in crate::reducer) fn queue_agent_result_interaction_edge(
        &mut self,
        observed: ObservedAgentResultEdge,
    ) -> Result<()> {
        let message_author = self.agent_path_for_thread(&observed.child_thread_id)?;
        let source = if let Some(source_item_id) = self.latest_assistant_message_item_for_turn(
            &observed.child_thread_id,
            &observed.child_codex_turn_id,
        ) {
            TraceAnchor::ConversationItem {
                item_id: source_item_id,
            }
        } else {
            // Child completion is delivered from AgentStatus, not from transcript
            // content. Failed or cancelled children can therefore notify the parent
            // without producing a final assistant message. Anchor those edges to
            // the child thread so the trace keeps the valid delivery instead of
            // inventing a missing conversation item.
            TraceAnchor::Thread {
                thread_id: observed.child_thread_id,
            }
        };

        self.queue_or_resolve_agent_interaction_edge(PendingAgentInteractionEdge {
            edge_id: observed.edge_id,
            kind: InteractionEdgeKind::AgentResult,
            source,
            target_thread_id: observed.parent_thread_id,
            message_author,
            delivery_match_content: observed.message.clone(),
            message_content: observed.message,
            message_content_from_delivery_match: false,
            unresolved_spawn_thread_id: None,
            started_at_unix_ms: observed.wall_time_unix_ms,
            ended_at_unix_ms: Some(observed.wall_time_unix_ms),
            carried_raw_payload_ids: observed
                .carried_payload
                .map(|payload| vec![payload.raw_payload_id])
                .unwrap_or_default(),
        })
    }

    /// Resolves pending agent edges whose target is the newly reduced conversation item.
    pub(in crate::reducer) fn resolve_pending_agent_edges_for_item(
        &mut self,
        item_id: &ConversationItemId,
    ) -> Result<()> {
        if self.is_interaction_edge_target_item(item_id) {
            return Ok(());
        }
        let Some(message_item) = self.inter_agent_message_item(item_id) else {
            return Ok(());
        };
        let Some(pending_index) = self
            .pending_agent_interaction_edges
            .iter()
            .position(|pending| {
                pending.target_thread_id == message_item.thread_id
                    && pending.message_author == message_item.author_agent_path
                    && (pending.delivery_match_content == message_item.delivery_match_content
                        || message_item.delivery_match_alternate_content.as_deref()
                            == Some(pending.delivery_match_content.as_str()))
            })
        else {
            return Ok(());
        };
        let mut pending = self.pending_agent_interaction_edges.remove(pending_index);
        apply_delivery_audit_content(&mut pending, message_item.audit_content);
        self.upsert_agent_interaction_edge_for_item(pending, item_id.clone())
    }

    fn queue_or_resolve_agent_interaction_edge(
        &mut self,
        pending: PendingAgentInteractionEdge,
    ) -> Result<()> {
        let mut pending = pending;
        if let Some(target) = self.find_unlinked_inter_agent_message_item(
            &pending.target_thread_id,
            &pending.message_author,
            &pending.delivery_match_content,
        ) {
            apply_delivery_audit_content(&mut pending, target.audit_content);
            return self.upsert_agent_interaction_edge_for_item(pending, target.item_id);
        }

        if let Some(existing) = self
            .pending_agent_interaction_edges
            .iter_mut()
            .find(|existing| existing.edge_id == pending.edge_id)
        {
            if existing.kind != pending.kind
                || existing.source != pending.source
                || existing.target_thread_id != pending.target_thread_id
                || existing.message_author != pending.message_author
                || existing.message_content != pending.message_content
                || existing.message_content_from_delivery_match
                    != pending.message_content_from_delivery_match
                || existing.delivery_match_content != pending.delivery_match_content
                || existing.unresolved_spawn_thread_id != pending.unresolved_spawn_thread_id
            {
                bail!(
                    "pending interaction edge {} was observed with conflicting delivery data",
                    pending.edge_id
                );
            }
            existing.started_at_unix_ms =
                existing.started_at_unix_ms.min(pending.started_at_unix_ms);
            existing.ended_at_unix_ms = match (existing.ended_at_unix_ms, pending.ended_at_unix_ms)
            {
                (Some(existing_ended), Some(pending_ended)) => {
                    Some(existing_ended.max(pending_ended))
                }
                (None, ended) | (ended, None) => ended,
            };
            extend_unique(
                &mut existing.carried_raw_payload_ids,
                pending.carried_raw_payload_ids,
            );
            return Ok(());
        }

        self.pending_agent_interaction_edges.push(pending);
        Ok(())
    }

    /// Materializes unresolved spawn edges that have a valid child-thread fallback target.
    pub(in crate::reducer) fn resolve_pending_spawn_edge_fallbacks(&mut self) -> Result<()> {
        let pending_edges = std::mem::take(&mut self.pending_agent_interaction_edges);
        for pending in pending_edges {
            let message_content = pending_edge_message_content(&pending);
            let Some(child_thread_id) = pending.unresolved_spawn_thread_id else {
                continue;
            };
            if pending.kind != InteractionEdgeKind::SpawnAgent {
                bail!(
                    "non-spawn interaction edge {} carried a spawn fallback target",
                    pending.edge_id
                );
            }
            if !self.rollout.threads.contains_key(&child_thread_id) {
                continue;
            }

            // Spawn normally resolves to the child task message because that is
            // where the delegated work first becomes model-visible. A child can
            // fail before that transcript item exists, but the spawned thread is
            // still real and the spawning tool still created it. Preserve that
            // relationship with the thread fallback instead of dropping the edge.
            self.upsert_interaction_edge(InteractionEdge {
                edge_id: pending.edge_id,
                kind: pending.kind,
                source: pending.source,
                target: TraceAnchor::Thread {
                    thread_id: child_thread_id,
                },
                message_content,
                started_at_unix_ms: pending.started_at_unix_ms,
                ended_at_unix_ms: pending.ended_at_unix_ms,
                carried_item_ids: Vec::new(),
                carried_raw_payload_ids: pending.carried_raw_payload_ids,
            })?;
        }
        Ok(())
    }

    fn upsert_agent_interaction_edge_for_item(
        &mut self,
        pending: PendingAgentInteractionEdge,
        target_item_id: ConversationItemId,
    ) -> Result<()> {
        let message_content = pending_edge_message_content(&pending);
        self.upsert_interaction_edge(InteractionEdge {
            edge_id: pending.edge_id,
            kind: pending.kind,
            source: pending.source,
            target: TraceAnchor::ConversationItem {
                item_id: target_item_id.clone(),
            },
            message_content,
            started_at_unix_ms: pending.started_at_unix_ms,
            ended_at_unix_ms: pending.ended_at_unix_ms,
            carried_item_ids: vec![target_item_id],
            carried_raw_payload_ids: pending.carried_raw_payload_ids,
        })
    }

    fn upsert_interaction_edge(&mut self, edge: InteractionEdge) -> Result<()> {
        if let Some(existing) = self.rollout.interaction_edges.get_mut(&edge.edge_id) {
            if existing.kind != edge.kind
                || existing.source != edge.source
                || existing.target != edge.target
            {
                bail!(
                    "interaction edge {} was observed with conflicting endpoints",
                    edge.edge_id
                );
            }
            existing.started_at_unix_ms = existing.started_at_unix_ms.min(edge.started_at_unix_ms);
            existing.ended_at_unix_ms = match (existing.ended_at_unix_ms, edge.ended_at_unix_ms) {
                (Some(existing_ended), Some(edge_ended)) => Some(existing_ended.max(edge_ended)),
                (None, ended) | (ended, None) => ended,
            };
            match (&existing.message_content, edge.message_content) {
                (Some(existing_message), Some(edge_message))
                    if existing_message != &edge_message =>
                {
                    bail!(
                        "interaction edge {} was observed with conflicting message content",
                        edge.edge_id
                    );
                }
                (None, Some(edge_message)) => existing.message_content = Some(edge_message),
                (Some(_), Some(_)) | (Some(_), None) | (None, None) => {}
            }
            extend_unique(&mut existing.carried_item_ids, edge.carried_item_ids);
            extend_unique(
                &mut existing.carried_raw_payload_ids,
                edge.carried_raw_payload_ids,
            );
            return Ok(());
        }

        self.rollout
            .interaction_edges
            .insert(edge.edge_id.clone(), edge);
        Ok(())
    }

    fn find_unlinked_inter_agent_message_item(
        &self,
        thread_id: &str,
        message_author: &str,
        delivery_match_content: &str,
    ) -> Option<InterAgentMessageTarget> {
        self.rollout
            .threads
            .get(thread_id)?
            .conversation_item_ids
            .iter()
            .find_map(|item_id| {
                if self.is_interaction_edge_target_item(item_id) {
                    return None;
                }
                let message_item = self.inter_agent_message_item(item_id)?;
                (message_item.author_agent_path == message_author
                    && (message_item.delivery_match_content == delivery_match_content
                        || message_item.delivery_match_alternate_content.as_deref()
                            == Some(delivery_match_content)))
                .then(|| InterAgentMessageTarget {
                    item_id: item_id.clone(),
                    audit_content: message_item.audit_content,
                })
            })
    }

    fn inter_agent_message_item(
        &self,
        item_id: &ConversationItemId,
    ) -> Option<InterAgentMessageItem> {
        let item = self.rollout.conversation_items.get(item_id)?;
        let fields = inter_agent_message_fields(item)?;
        let thread = self.rollout.threads.get(&item.thread_id)?;
        if fields.recipient_agent_path != thread.agent_path {
            return None;
        }
        Some(InterAgentMessageItem {
            thread_id: item.thread_id.clone(),
            author_agent_path: fields.author_agent_path,
            delivery_match_content: fields.delivery_match_content,
            delivery_match_alternate_content: fields.delivery_match_alternate_content,
            audit_content: fields.audit_content,
        })
    }

    fn agent_path_for_thread(&self, thread_id: &str) -> Result<String> {
        self.rollout
            .threads
            .get(thread_id)
            .map(|thread| thread.agent_path.clone())
            .with_context(|| format!("agent edge referenced unknown thread {thread_id}"))
    }

    fn is_interaction_edge_target_item(&self, item_id: &ConversationItemId) -> bool {
        self.rollout
            .interaction_edges
            .values()
            .any(|edge| matches!(&edge.target, TraceAnchor::ConversationItem { item_id: target } if target == item_id))
    }

    fn latest_assistant_message_item_for_turn(
        &self,
        thread_id: &str,
        codex_turn_id: &str,
    ) -> Option<ConversationItemId> {
        self.rollout
            .conversation_items
            .values()
            .filter(|item| {
                item.thread_id == thread_id
                    && item.codex_turn_id.as_deref() == Some(codex_turn_id)
                    && item.role == ConversationRole::Assistant
                    && item.kind == ConversationItemKind::Message
                    && item.agent_message.is_none()
            })
            .max_by_key(|item| item.first_seen_at_unix_ms)
            .map(|item| item.item_id.clone())
    }
}

fn extend_unique<T: PartialEq>(items: &mut Vec<T>, new_items: Vec<T>) {
    for item in new_items {
        if !items.contains(&item) {
            items.push(item);
        }
    }
}

fn tool_edge_id(tool_call_id: &ToolCallId) -> String {
    format!("edge:tool:{tool_call_id}")
}

fn tool_call_source_matches(anchor: &TraceAnchor, tool_call_id: &ToolCallId) -> bool {
    matches!(anchor, TraceAnchor::ToolCall { tool_call_id: source } if source == tool_call_id)
}

fn push_unique(items: &mut Vec<String>, item: &str) {
    if !items.iter().any(|existing| existing == item) {
        items.push(item.to_string());
    }
}

fn non_empty_edge_message_content(message_content: &str) -> Option<String> {
    (!message_content.trim().is_empty()).then(|| message_content.to_string())
}

fn invocation_audit_content(invocation: &Value) -> Option<String> {
    let arguments = invocation.get("payload")?.get("arguments")?.as_str()?;
    let arguments = serde_json::from_str::<Value>(arguments).ok()?;
    non_empty_edge_message_content(arguments.get("task_message")?.as_str()?)
}

fn pending_edge_message_content(pending: &PendingAgentInteractionEdge) -> Option<String> {
    if pending.message_content_from_delivery_match {
        None
    } else {
        non_empty_edge_message_content(&pending.message_content)
    }
}

fn apply_delivery_audit_content(
    pending: &mut PendingAgentInteractionEdge,
    audit_content: Option<String>,
) {
    if pending.message_content_from_delivery_match {
        pending.message_content = audit_content
            .filter(|content| !content.trim().is_empty())
            .unwrap_or_default();
        pending.message_content_from_delivery_match = false;
    }
}

fn inter_agent_message_fields(item: &ConversationItem) -> Option<InterAgentMessageFields> {
    if item.role != ConversationRole::Assistant || item.kind != ConversationItemKind::Message {
        return None;
    }

    if let Some(agent_message) = &item.agent_message {
        let mut plaintext_content = None;
        let mut encrypted_content = None;
        for part in &item.body.parts {
            match part {
                ConversationPart::Text { text } => {
                    if plaintext_content.replace(text.clone()).is_some() {
                        return None;
                    }
                }
                ConversationPart::Encoded { label, value } if label == "encrypted_content" => {
                    if encrypted_content.replace(value.clone()).is_some() {
                        return None;
                    }
                }
                ConversationPart::Code { .. }
                | ConversationPart::Encoded { .. }
                | ConversationPart::Json { .. }
                | ConversationPart::PayloadRef { .. }
                | ConversationPart::Summary { .. } => return None,
            }
        }
        let (delivery_match_content, delivery_match_alternate_content, audit_content) =
            match encrypted_content {
                Some(encrypted_content) => (encrypted_content, None, None),
                None => {
                    let plaintext_content = plaintext_content?;
                    let payload = plaintext_agent_message_payload(
                        &plaintext_content,
                        &agent_message.author,
                        &agent_message.recipient,
                    );
                    let audit_content =
                        non_empty_edge_message_content(payload.unwrap_or(&plaintext_content));
                    let alternate_content = payload.map(str::to_string);
                    (plaintext_content, alternate_content, audit_content)
                }
            };
        return Some(InterAgentMessageFields {
            author_agent_path: agent_message.author.clone(),
            recipient_agent_path: agent_message.recipient.clone(),
            delivery_match_content,
            delivery_match_alternate_content,
            audit_content,
        });
    }

    // Legacy/unencoded deliveries are assistant messages whose text is serialized
    // `InterAgentCommunication`. Treat only that exact transport shape as an edge
    // target; ordinary assistant JSON must not be mistaken for cross-thread delivery.
    if let [ConversationPart::Text { text }] = item.body.parts.as_slice() {
        let communication = serde_json::from_str::<InterAgentCommunication>(text).ok()?;
        let author_agent_path = communication.author.to_string();
        let recipient_agent_path = communication.recipient.to_string();
        let alternate_content = if communication.encrypted_content.is_none() {
            plaintext_agent_message_payload(
                &communication.content,
                &author_agent_path,
                &recipient_agent_path,
            )
            .map(str::to_string)
        } else {
            None
        };
        let audit_content = non_empty_edge_message_content(
            alternate_content
                .as_deref()
                .unwrap_or(&communication.content),
        );
        let delivery_match_content = communication
            .encrypted_content
            .unwrap_or_else(|| communication.content.clone());
        return Some(InterAgentMessageFields {
            author_agent_path,
            recipient_agent_path,
            delivery_match_content,
            delivery_match_alternate_content: alternate_content,
            audit_content,
        });
    }

    let author_agent_path =
        encoded_part_value(&item.body.parts, "agent_message.author")?.to_string();
    let recipient_agent_path =
        encoded_part_value(&item.body.parts, "agent_message.recipient")?.to_string();
    let delivery_match_content =
        encoded_part_value(&item.body.parts, "encrypted_content")?.to_string();
    Some(InterAgentMessageFields {
        author_agent_path,
        recipient_agent_path,
        delivery_match_content,
        delivery_match_alternate_content: None,
        audit_content: None,
    })
}

fn plaintext_agent_message_payload<'a>(
    content: &'a str,
    author: &str,
    recipient: &str,
) -> Option<&'a str> {
    ["MESSAGE", "NEW_TASK"]
        .into_iter()
        .find_map(|message_type| {
            let prefix = format!(
                "Message Type: {message_type}\nTask name: {recipient}\nSender: {author}\nPayload:\n"
            );
            content.strip_prefix(&prefix)
        })
}

fn encoded_part_value<'a>(parts: &'a [ConversationPart], label: &str) -> Option<&'a str> {
    parts.iter().find_map(|part| {
        if let ConversationPart::Encoded {
            label: part_label,
            value,
        } = part
            && part_label == label
        {
            Some(value.as_str())
        } else {
            None
        }
    })
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;

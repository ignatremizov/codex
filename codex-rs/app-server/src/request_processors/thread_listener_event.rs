//! Shared listener event handling for normal delivery and bounded resume drains.

use super::response_item_transcript::emit_response_item_transcript_changes;
use super::thread_processor::THREAD_ITEMS_MAX_LIMIT;
use super::thread_resume_boundary::ResumeEventHandler;
use super::*;
use codex_protocol::protocol::Event;

pub(super) struct ThreadListenerEventHandler<'a> {
    pub(super) conversation_id: ThreadId,
    pub(super) conversation: &'a Arc<CodexThread>,
    pub(super) turn_cost_worker: Option<&'a crate::turn_cost_worker::TurnCostWorkerHandle>,
    pub(super) thread_manager: &'a Arc<ThreadManager>,
    pub(super) thread_state_manager: &'a ThreadStateManager,
    pub(super) thread_state: &'a Arc<Mutex<ThreadState>>,
    pub(super) thread_watch_manager: &'a ThreadWatchManager,
    pub(super) outgoing: &'a Arc<OutgoingMessageSender>,
    pub(super) config: &'a codex_core::config::Config,
    pub(super) mcp_result_release: McpResultRelease<'a>,
}

impl ResumeEventHandler for ThreadListenerEventHandler<'_> {
    async fn process_event(&mut self, event: Event) {
        process_thread_listener_event(
            event,
            self.conversation_id,
            self.conversation,
            self.turn_cost_worker,
            self.thread_manager,
            self.thread_state_manager,
            self.thread_state,
            self.thread_watch_manager,
            self.outgoing,
            self.config,
            &mut self.mcp_result_release,
        )
        .await;
    }
}

pub(super) struct McpResultRelease<'a> {
    thread_store: Option<&'a dyn codex_thread_store::ThreadStore>,
    listener_generation: u64,
    turn_id: String,
    item_ids: Vec<String>,
}

impl<'a> McpResultRelease<'a> {
    pub(super) fn new(
        thread_store: Option<&'a dyn codex_thread_store::ThreadStore>,
        listener_generation: u64,
    ) -> Self {
        Self {
            thread_store,
            listener_generation,
            turn_id: String::new(),
            item_ids: Vec::new(),
        }
    }

    fn observe(&mut self, thread_id: ThreadId, event: &EventMsg) -> Option<ThreadItemsReadParams> {
        self.thread_store?;
        if let EventMsg::McpToolCallEnd(call) = event
            && call.is_success()
            && !call.turn_id.is_empty()
        {
            if self.turn_id != call.turn_id {
                self.turn_id.clone_from(&call.turn_id);
                self.item_ids.clear();
            }
            self.item_ids.push(call.call_id.clone());
            return (self.item_ids.len() == THREAD_ITEMS_MAX_LIMIT).then(|| {
                ThreadItemsReadParams {
                    thread_id: thread_id.to_string(),
                    turn_id: self.turn_id.clone(),
                    item_ids: std::mem::take(&mut self.item_ids),
                }
            });
        }
        None
    }

    async fn release(&self, batch: ThreadItemsReadParams, thread_state: &Mutex<ThreadState>) {
        // Storage may hold only a preview. A failed lookup leaves live results intact.
        if let Some(store) = self.thread_store
            && let Ok(saved) = ThreadRequestProcessor::read_thread_items(store, batch).await
        {
            let mut state = thread_state.lock().await;
            if state.listener_generation == self.listener_generation {
                state.release_saved_mcp_results(&saved.data);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_thread_listener_event(
    event: Event,
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    turn_cost_worker: Option<&crate::turn_cost_worker::TurnCostWorkerHandle>,
    thread_manager: &Arc<ThreadManager>,
    thread_state_manager: &ThreadStateManager,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    outgoing: &Arc<OutgoingMessageSender>,
    config: &codex_core::config::Config,
    mcp_result_release: &mut McpResultRelease<'_>,
) {
    if super::thread_rollback::handle_event(
        &event,
        conversation_id,
        conversation,
        thread_manager,
        thread_state,
        thread_watch_manager,
        outgoing,
        config,
    )
    .await
    {
        return;
    }
    if let Some(worker) = turn_cost_worker {
        worker.observe_event(conversation_id, config, &event, || {
            conversation.session_telemetry()
        });
    }

    // Track the event before emitting any typed translations so thread-local state such as raw
    // event opt-in stays synchronized with the conversation.
    let (raw_events_enabled, transcript_item_changes, terminal_summary) = {
        let mut thread_state = thread_state.lock().await;
        let changes = thread_state.track_current_turn_event(&event.id, &event.msg);
        let transcript_item_changes = if matches!(&event.msg, EventMsg::RawResponseItem(_)) {
            changes.changed_items
        } else {
            Vec::new()
        };
        let terminal_summary = matches!(
            &event.msg,
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)
        )
        .then(|| {
            thread_state
                .turn_summaries
                .get(&event.id)
                .cloned()
                .unwrap_or_default()
        });
        (
            thread_state.experimental_raw_events,
            transcript_item_changes,
            terminal_summary,
        )
    };
    let suppress_raw_event = matches!(
        &event.msg,
        EventMsg::RawResponseItem(_)
            | EventMsg::RawResponseCompleted(_)
            | EventMsg::PrivateSessionEvent(_)
    ) && !raw_events_enabled;
    if suppress_raw_event && transcript_item_changes.is_empty() {
        return;
    }

    let subscribed_connection_ids = thread_state_manager
        .subscribed_connection_ids(conversation_id)
        .await;
    let thread_outgoing = ThreadScopedOutgoingMessageSender::new(
        Arc::clone(outgoing),
        subscribed_connection_ids,
        conversation_id,
    );

    // Keep the committed read receipt ahead of the terminal notification in either drain path.
    if let Some(summary) = terminal_summary
        && let Some(db) =
            super::thread_read_state::publish(&event, conversation_id, conversation, &summary).await
    {
        super::thread_read_state::notify(&db, outgoing, conversation_id).await;
    }
    let mcp_batch = mcp_result_release.observe(conversation_id, &event.msg);
    if !suppress_raw_event {
        apply_bespoke_event_handling(
            event,
            conversation_id,
            Arc::clone(conversation),
            Arc::clone(thread_manager),
            thread_outgoing,
            Arc::clone(thread_state),
            thread_watch_manager.clone(),
        )
        .await;
    }
    if !transcript_item_changes.is_empty() {
        let Some(_delivery_permit) = thread_state_manager
            .acquire_typed_transcript_delivery_permit(conversation_id)
            .await
        else {
            return;
        };
        let transcript_connection_ids = thread_state_manager
            .typed_transcript_connection_ids(conversation_id)
            .await;
        let transcript_outgoing = ThreadScopedOutgoingMessageSender::new(
            Arc::clone(outgoing),
            transcript_connection_ids,
            conversation_id,
        );
        emit_response_item_transcript_changes(
            conversation_id,
            transcript_item_changes,
            &transcript_outgoing,
        )
        .await;
    }
    if let Some(batch) = mcp_batch {
        mcp_result_release.release(batch, thread_state).await;
    }
}

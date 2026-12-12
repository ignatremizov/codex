//! Load bounded history pages into the transcript before updating its owned or inline viewport.

use std::collections::HashMap;
use std::collections::HashSet;

use super::view_history::HistoryOutput;
use super::view_history::HistoryPrint;
use super::*;
use crate::app_server_session::LoadedOlderHistoryPage;
use crate::app_server_session::OlderHistoryPageContents;
use crate::app_server_session::OlderHistoryPageRequest;
use crate::exec_cell::OutputPreviewLineLimits;
use crate::pager_overlay::TranscriptHistoryState;
use crate::thread_transcript::RawReasoningVisibility;
use crate::thread_transcript::TranscriptCells;
use crate::thread_transcript::thread_items_to_transcript_cells_with_preview_line_limits;

#[path = "history_completion.rs"]
mod completion;
#[path = "history_page_view.rs"]
mod page_view;

const SCROLLBACK_REFILL_MAX_WAIT: Duration = Duration::from_secs(5);

impl App {
    /// Start one bounded page request shared by scrollback refill and the transcript overlay.
    pub(crate) fn request_older_history_page(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> bool {
        if self.resume_parked_history(app_server, thread_id) {
            return true;
        }
        let Some(store) = self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .map(|channel| Arc::clone(&channel.store))
        else {
            return false;
        };
        let Some(load) = app_server.begin_older_history_page(thread_id) else {
            return false;
        };
        let request = load.request.clone();
        tracing::debug!(
            %thread_id,
            cursor = %request.cursor,
            overlay = self.overlay.is_some(),
            "loading older transcript history page"
        );
        let key = app_server.backend_id().thread(thread_id);
        let app_event_tx = self.backend_completion_sender(key.backend_id);
        tokio::spawn(async move {
            // Only metadata is needed to associate the bounded item page with its turns.
            // Never retain this store guard while waiting for server responses.
            let (turns, compaction_summary_evictions) = {
                let store = store.lock().await;
                let turns = store
                    .turns
                    .iter()
                    .map(|turn| Turn {
                        id: turn.id.clone(),
                        client_turn_id: turn.client_turn_id.clone(),
                        root_turn_id: turn.root_turn_id.clone(),
                        items: Vec::new(),
                        items_view: turn.items_view,
                        status: turn.status.clone(),
                        error: turn.error.clone(),
                        started_at: turn.started_at,
                        completed_at: turn.completed_at,
                        duration_ms: turn.duration_ms,
                    })
                    .collect();
                (turns, store.compaction_summary_evictions)
            };
            let result = load
                .fetch(turns)
                .await
                .map(|mut page| {
                    page.compaction_summary_evictions = compaction_summary_evictions;
                    page
                })
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::OlderThreadHistoryLoaded {
                key,
                request,
                result,
            });
        });
        true
    }

    pub(super) fn resume_visible_history(
        &mut self,
        server: &mut AppServerSession,
        focused: ThreadId,
    ) {
        self.resume_parked_history(server, focused);
        if let Some(peer) = self
            .active_side_parent_thread_id()
            .or_else(|| self.side_thread_for_parent(focused))
        {
            self.resume_parked_history(server, peer);
        }
    }

    fn resume_parked_history(&mut self, server: &mut AppServerSession, id: ThreadId) -> bool {
        let Some((request, result)) = server.take_deferred_history_page(id) else {
            return false;
        };
        let key = server.backend_id().thread(id);
        self.backend_completion_sender(key.backend_id)
            .send(AppEvent::OlderThreadHistoryLoaded {
                key,
                request,
                result,
            });
        true
    }

    pub(super) async fn handle_older_history_page(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        request: &OlderHistoryPageRequest,
        result: Result<LoadedOlderHistoryPage, String>,
    ) -> Result<()> {
        if !app_server.is_older_history_page_pending(thread_id, request) {
            return Ok(());
        }
        let key = app_server.backend_id().thread(thread_id);
        let foreign = key.backend_id != self.thread_views.selected_backend_id();
        // The connection mailbox can overtake local resets and their replayed rows.
        let parked = self.thread_views.current_key() != Some(key);
        let replaying = !parked
            && (self.pending_thread_switch_resets != 0
                || self.initial_history_replay_buffer.is_some());
        let waiting_side = foreign && self.threads.live_side_channel(key).is_some();
        let retained = self
            .thread_views
            .get(key)
            .is_some_and(|view| view.parked.is_some());
        if replaying || waiting_side || retained {
            app_server.defer_history_page(thread_id, request, result);
            return Ok(());
        }
        if foreign
            || self.view_for_thread(thread_id).is_none()
            || (!parked && tui.is_owned_screen() && !self.scrollback_has_older_history)
        {
            app_server.cancel_older_history_page(thread_id, request);
            return Ok(());
        }
        let mut page = result.map_err(|err| color_eyre::eyre::eyre!(err))?;
        let Some(store) = self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .map(|channel| Arc::clone(&channel.store))
        else {
            app_server.cancel_older_history_page(thread_id, request);
            return Ok(());
        };
        let mut locked_store = store.lock().await;
        // A page loaded before a summary landed can arrive after the live update.
        // Reconcile it before committing its data to either cached turns or retained cells.
        let has_pending_summary = super::compaction_summary::reconcile_history_page(
            &locked_store.buffer,
            &mut page.contents.turns,
            &mut page.contents.items,
        );
        if has_pending_summary
            && page.compaction_summary_evictions != locked_store.compaction_summary_evictions
        {
            // A deferred response can outlive the particular notification it needs. Retry its
            // cursor against persisted history rather than installing an irreversibly stale row.
            drop(locked_store);
            app_server.cancel_older_history_page(thread_id, request);
            self.request_older_history_page(app_server, thread_id);
            return Ok(());
        }
        let Some(OlderHistoryPageContents {
            turns,
            mut items,
            snapshotted_turn_ids,
        }) = app_server.apply_older_history_page(thread_id, request, page)
        else {
            return Ok(());
        };
        let cwd = locked_store
            .session
            .as_ref()
            .and_then(|session| session.cwd.to_abs_path().ok())
            .unwrap_or_else(|| self.config.cwd.clone());
        let inserted = reconcile_older_turns(&mut locked_store.turns, turns, &snapshotted_turn_ids);
        items.retain(|(turn_id, item)| {
            inserted
                .get(turn_id)
                .is_some_and(|ids| ids.contains(item.id()))
        });
        let turns = &locked_store.turns;
        let hidden_item_ids = hidden_review_item_ids(turns);
        let visibility = if self.config.show_raw_agent_reasoning {
            RawReasoningVisibility::Visible
        } else {
            RawReasoningVisibility::Hidden
        };
        let width = tui.terminal.last_known_screen_size.width;
        self.remove_hidden_review_cells(tui, turns, &hidden_item_ids, thread_id, &cwd, visibility);
        let split_turn = items
            .last()
            .and_then(|(turn_id, last)| {
                turns.iter().find(|turn| {
                    turn.id == *turn_id
                        && matches!(turn.status, TurnStatus::Completed | TurnStatus::Interrupted)
                        && turn.items.last().is_some_and(|item| item.id() != last.id())
                })
            })
            .filter(|_| self.local_settings.transcript_mode.is_owned());
        let split_insertion = self
            .view_for_thread(thread_id)
            .and_then(|target| split_image_insertion(&target.transcript_cells, split_turn));
        let (mut cells, split_images) = self.project_older_history_cells(
            items,
            turns,
            &hidden_item_ids,
            thread_id,
            &cwd,
            visibility,
            split_insertion.is_some(),
        );
        for cell in &mut cells {
            if let Some(cell) = Arc::get_mut(cell) {
                self.prepare_collab_history(app_server, cell);
            }
        }
        let has_older = app_server.has_older_history(thread_id);
        let metadata = crate::thread_transcript::collab_agent_metadata_from_items(
            turns.iter().flat_map(Turn::item_payloads),
        );
        if let Some((target, mut overlay)) = self.history_page_target(thread_id) {
            let close = target.insert_older_page(
                overlay.as_deref_mut(),
                cells,
                split_images,
                split_insertion,
                turns,
                has_older,
            );
            for (id, metadata) in metadata {
                target.chat_widget.merge_collab_agent_metadata(id, metadata);
            }
            target.refresh_collab_rows(overlay);
            if close && !parked {
                self.close_transcript_overlay(tui);
            }
        }
        drop(locked_store);

        if parked || tui.is_owned_screen() {
            self.finish_owned_history_page(tui, app_server, thread_id);
            return Ok(());
        }
        self.finish_inline_history_page(tui, app_server, thread_id, width);
        Ok(())
    }

    pub(super) fn fail_older_history_page(&mut self, tui: &tui::Tui, thread_id: ThreadId) {
        let Some((target, overlay)) = self.history_page_target(thread_id) else {
            return;
        };
        target.transcript_view.history = TranscriptHistoryState::Failed;
        if target.transcript_reflow.refill_deadline.is_some() {
            target.transcript_reflow.schedule_immediate();
        }
        if let Some(Overlay::Transcript(overlay)) = overlay {
            overlay.set_history_state(TranscriptHistoryState::Failed);
        }
        tui.frame_requester().schedule_frame();
    }

    /// Project each terminal row on the page containing the end of its turn.
    #[allow(
        clippy::too_many_arguments,
        reason = "Projection needs the thread context and whether its split turn has a rendered end."
    )]
    fn project_older_history_cells(
        &mut self,
        mut items: Vec<(String, ThreadItemPayload)>,
        turns: &[Turn],
        hidden_item_ids: &HashSet<(&str, &str)>,
        thread_id: ThreadId,
        cwd: &std::path::Path,
        visibility: RawReasoningVisibility,
        relocate_split_images: bool,
    ) -> (TranscriptCells, TranscriptCells) {
        let mut unfinished = HashSet::new();
        if matches!(self.app_server_target, AppServerTarget::Cloud)
            && let Some(thread) = self.view_for_thread_mut(thread_id)
            && thread.chat_widget.thread_id() == Some(thread_id)
        {
            // A live cell can outlast its notification. Keep the row in the store,
            // but don't prepend it again when paging across the recovery window.
            items.retain(|(turn, item)| {
                !thread.chat_widget.has_rendered_cloud_text(turn, item.id())
            });
            for (turn_id, item) in items.iter().rev().filter(|(turn, item)| {
                matches!(item, ThreadItemPayload::AgentMessage { .. })
                    && !hidden_item_ids.contains(&(turn.as_str(), item.id()))
            }) {
                if let Some(turn) = turns.iter().find(|turn| turn.id == *turn_id)
                    && let Some(entry) = turn.items.iter().find(|entry| entry.id() == item.id())
                    && let Some(key) =
                        thread
                            .chat_widget
                            .remember_older_cloud_reply(turn_id, entry, &turn.status)
                {
                    unfinished.insert(key);
                }
            }
        }
        let mut cells = Vec::new();
        let mut split_images = Vec::new();
        let output_preview_line_limits = OutputPreviewLineLimits {
            command: self.local_settings.tui.command_output_preview_lines,
            user_shell: self.local_settings.tui.user_shell_output_preview_lines,
        };
        let agent_preview_line_limits = (&self.local_settings.tui).into();
        let project = |items: &[(String, ThreadItemPayload)], config: &Config| {
            let mut cells = thread_items_to_transcript_cells_with_preview_line_limits(
                Some(thread_id),
                cwd,
                items.iter().map(|(_, item)| item.clone()),
                visibility,
                Some(config),
                output_preview_line_limits,
                agent_preview_line_limits,
            );
            crate::thread_transcript::attach_projected_user_identities(
                &cells,
                items
                    .iter()
                    .map(|(turn_id, item)| (Some(turn_id.as_str()), item)),
            );
            super::compaction_summary::bind_page_cells(&mut cells, items);
            cells
        };
        for (range, turn_end) in completion::group_turn_items(&items, turns) {
            let start = cells.len();
            // Internal prompts stay invisible, but still separate adjacent tool groups.
            for visible in items[range]
                .split(|(turn_id, item)| hidden_item_ids.contains(&(turn_id.as_str(), item.id())))
            {
                for chunk in visible.split_inclusive(|(turn, item)| {
                    unfinished.contains(&(turn.clone(), item.id().to_owned()))
                }) {
                    let anchor = chunk.last().and_then(|(turn, item)| {
                        let key = (turn.clone(), item.id().to_owned());
                        unfinished.get(&key).cloned()
                    });
                    let split = chunk.len() - usize::from(anchor.is_some());
                    cells.extend(project(&chunk[..split], &self.config));
                    if let Some(key) = anchor {
                        let mut cell = project(&chunk[split..], &self.config)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| {
                                Arc::new(history_cell::PendingAgentMessageCell(key.clone()))
                            });
                        if let Some(markdown) = Arc::get_mut(&mut cell).and_then(|cell| {
                            cell.as_any_mut()
                                .downcast_mut::<history_cell::AgentMarkdownCell>()
                        }) {
                            markdown.interrupted_item = Some(key);
                            markdown.completed_item_id = None;
                        }
                        cells.push(cell);
                    }
                }
            }
            let Some(turn) = turn_end else {
                if relocate_split_images {
                    split_images.extend(
                        cells.extract_if(start.., |cell| generated_image(cell.as_ref()).is_some()),
                    );
                }
                continue;
            };
            if self.local_settings.transcript_mode.is_owned()
                && turn.status != TurnStatus::InProgress
            {
                cells[start..].sort_by_key(|cell| generated_image(cell.as_ref()).is_some());
            }
            if turn.status == TurnStatus::Interrupted
                && !self.threads.side_threads.contains_key(&thread_id)
            {
                cells.push(Arc::new(history_cell::InterruptionNotice(Some(
                    turn.id.clone(),
                ))));
            }
            if turn.status == TurnStatus::Completed
                && let Some(completion) = self.view_for_thread_mut(thread_id).and_then(|target| {
                    target
                        .chat_widget
                        .completion_cell(turn, Some(ReplayKind::ResumeInitialMessages))
                })
            {
                cells.push(Arc::new(completion));
            }
        }
        for cell in cells
            .iter_mut()
            .chain(&mut split_images)
            .filter_map(Arc::get_mut)
        {
            self.link_viewed_image(cell, &self.app_server_target);
        }
        (cells, split_images)
    }

    pub(super) fn insert_recovered_history_cell(
        &mut self,
        tui: &mut tui::Tui,
        cell: Box<dyn HistoryCell>,
        order: &crate::thread_transcript::RecoveryOrder,
    ) {
        self.update_history(tui, |view, output| {
            view.insert_recovered_history_cell(output, cell, order);
        });
    }
}

impl ThreadView {
    /// Splice an interior gap like an older page. Native terminals cannot rewrite
    /// printed rows without erasing shell scrollback, so only print new tail rows.
    pub(super) fn insert_recovered_history_cell(
        &mut self,
        output: &mut HistoryOutput<'_>,
        cell: Box<dyn HistoryCell>,
        order: &crate::thread_transcript::RecoveryOrder,
    ) {
        let position = order.position(cell.as_ref());
        let Some(index) = self
            .transcript_cells
            .iter()
            .position(|row| order.position(row.as_ref()) > position)
        else {
            self.insert_history_cell(output, cell);
            return;
        };
        let cell: Arc<dyn HistoryCell> = cell.into();
        if output.native_width.is_some() {
            let next = self.transcript_cells[index..]
                .iter()
                .find(|row| !row.as_any().is::<history_cell::PendingAgentMessageCell>());
            if next.is_none_or(|row| order.position(row.as_ref()) == Some(order.last_end)) {
                if !self.native_history.insert(&cell) {
                    output.print = Some(HistoryPrint::Cell(Arc::clone(&cell)));
                }
            } else if order.native_notice.set(()).is_ok() {
                output.print = Some(HistoryPrint::TranscriptHint);
            }
        }
        let cells = vec![cell];
        use crate::app_backtrack::user_count;
        let selection = &mut self.backtrack.nth_user_message;
        if self.backtrack.overlay_preview_active
            && user_count(&self.transcript_cells[..index]) <= *selection
        {
            *selection = selection.saturating_add(user_count(&cells));
        }
        if let Some(Overlay::Transcript(overlay)) = output.overlay.as_deref_mut() {
            overlay.insert_history_page(index, cells.clone());
        }
        self.transcript_cells.splice(index..index, cells);
        self.transcript_view
            .history_loaded(&self.transcript_cells, index..index + 1);
        output.refresh_backtrack =
            self.backtrack.overlay_preview_active && output.overlay.is_none();
        output.redraw = true;
    }
}

impl App {
    pub(super) fn insert_transcript_hint(&mut self, tui: &mut tui::Tui) {
        let width = tui.terminal.last_known_screen_size.width;
        let mut lines = Vec::new();
        self.prepend_transcript_hint(&mut lines, width, /*row_cap*/ None);
        self.insert_rendered_history_lines(tui, lines);
    }

    /// Continue explicit history traversal without rewriting native scrollback.
    fn finish_owned_history_page(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let focused = self.current_displayed_thread_id() == Some(thread_id);
        let browsing = focused && self.browsing_needs_history();
        let has_older = app_server.has_older_history(thread_id);
        let Some(target) = self.view_for_thread_mut(thread_id) else {
            return;
        };
        let view = &mut target.transcript_view;
        let continue_to_start = view.history == TranscriptHistoryState::LoadingBeginning;
        view.history = if has_older {
            TranscriptHistoryState::Partial
        } else {
            TranscriptHistoryState::Complete
        };
        if continue_to_start && !has_older {
            view.finish_jump_to_beginning(&target.transcript_cells);
        }
        if has_older
            && (continue_to_start || browsing || (focused && self.transcript_needs_history()))
            && self.request_older_history_page(app_server, thread_id)
            && let Some(target) = self.view_for_thread_mut(thread_id)
        {
            target.transcript_view.history = if continue_to_start {
                TranscriptHistoryState::LoadingBeginning
            } else {
                TranscriptHistoryState::LoadingOlder
            };
        }
        tui.frame_requester().schedule_frame();
    }

    /// Update the overlay per page and batch native scrollback replays.
    fn finish_inline_history_page(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        width: u16,
    ) {
        let mut continue_to_start = false;
        if let Some(overlay) = self
            .overlay
            .as_mut()
            .and_then(Overlay::active_transcript_mut)
        {
            let previous_state = overlay.set_history_state(
                if self.thread_views.current().scrollback_has_older_history {
                    TranscriptHistoryState::Partial
                } else {
                    TranscriptHistoryState::Complete
                },
            );
            continue_to_start = previous_state == TranscriptHistoryState::LoadingBeginning
                && self.scrollback_has_older_history;
            // Finish a deferred refill if the overlay opened between pages.
            if self.transcript_reflow.refill_deadline.take().is_some() {
                self.schedule_immediate_resize_reflow(tui);
            }
        } else {
            let wrap_width = self.chat_widget.history_wrap_width(width);
            let rendered_rows = self
                .render_transcript_lines_for_reflow(wrap_width)
                .lines
                .len();
            if self.scrollback_history_needs_top_up(rendered_rows)
                && self.request_older_history_page(app_server, thread_id)
            {
                // Bound the wait from the first buffered page, even if later requests stall.
                if self.transcript_reflow.refill_deadline.is_none() {
                    self.transcript_reflow.refill_deadline =
                        Some(Instant::now() + SCROLLBACK_REFILL_MAX_WAIT);
                    tui.frame_requester()
                        .schedule_frame_in(SCROLLBACK_REFILL_MAX_WAIT);
                }
                return;
            }
            self.transcript_reflow.refill_deadline = None;
            self.schedule_immediate_resize_reflow(tui);
        }
        if continue_to_start
            && self.request_older_history_page(app_server, thread_id)
            && let Some(overlay) = self
                .overlay
                .as_mut()
                .and_then(Overlay::active_transcript_mut)
        {
            overlay.set_history_state(TranscriptHistoryState::LoadingBeginning);
        }
        tui.frame_requester().schedule_frame();
    }
}

fn generated_image(cell: &dyn HistoryCell) -> Option<&history_cell::ImageGenerationHistoryCell> {
    cell.as_any()
        .downcast_ref::<history_cell::ImageGenerationHistoryCell>()
        .filter(|image| image.is_turn_output())
}

/// The first page can contain the answer while an older page contains its image.
fn split_image_insertion(
    existing: &[Arc<dyn HistoryCell>],
    split_turn: Option<&Turn>,
) -> Option<usize> {
    let turn = split_turn?;
    let end = existing.iter().position(|cell| {
        let cell = cell.as_any();
        cell.downcast_ref::<history_cell::FinalMessageSeparator>()
            .is_some_and(|cell| cell.turn_id.as_deref() == Some(turn.id.as_str()))
            || cell
                .downcast_ref::<history_cell::InterruptionNotice>()
                .is_some_and(|cell| cell.0.as_deref() == Some(turn.id.as_str()))
    })?;
    Some(
        existing[..end]
            .iter()
            .rposition(|cell| generated_image(cell.as_ref()).is_none())
            .map_or(0, |index| index + 1),
    )
}

/// Classify internal review prompts across page boundaries before rendering any older items.
pub(super) fn hidden_review_item_ids(turns: &[Turn]) -> HashSet<(&str, &str)> {
    let mut hidden = HashSet::new();
    let mut review_mode = false;
    for (index, turn) in turns.iter().enumerate() {
        let hidden_nested_review_turn = index
            .checked_sub(/*rhs*/ 1)
            .and_then(|previous| turns.get(previous))
            .is_some_and(|previous| {
                crate::app_backtrack::is_hidden_nested_review_turn(previous, turn)
            });
        for item in &turn.items {
            match &item.payload {
                ThreadItemPayload::EnteredReviewMode { .. } => review_mode = true,
                ThreadItemPayload::ExitedReviewMode { .. } => review_mode = false,
                ThreadItemPayload::UserMessage { .. }
                    if review_mode || hidden_nested_review_turn =>
                {
                    hidden.insert((turn.id.as_str(), item.id()));
                }
                _ => {}
            }
        }
    }
    hidden
}

/// Merge already loaded older turns without overwriting newer live items.
pub(super) fn merge_older_turns(current: &mut Vec<Turn>, older: Vec<Turn>) {
    reconcile_older_turns(current, older, &HashSet::new());
}

/// Merge only page items into the latest store, preserving live item payloads and turn state.
fn reconcile_older_turns(
    current: &mut Vec<Turn>,
    incoming: Vec<Turn>,
    snapshotted_turn_ids: &HashSet<String>,
) -> HashMap<String, HashSet<String>> {
    let indices = current
        .iter()
        .enumerate()
        .map(|(index, turn)| (turn.id.clone(), index))
        .collect::<HashMap<_, _>>();
    let mut inserted = HashMap::<String, HashSet<String>>::new();
    let mut older = Vec::new();
    for mut turn in incoming {
        if snapshotted_turn_ids.contains(&turn.id) && !indices.contains_key(&turn.id) {
            continue;
        }
        if let Some(&index) = indices.get(&turn.id) {
            let retained = &mut current[index];
            if retained.items_view == codex_app_server_protocol::TurnItemsView::NotLoaded {
                retained.items_view = turn.items_view;
            }
            let mut known = retained
                .items
                .iter()
                .map(|item| item.id().to_string())
                .collect::<HashSet<_>>();
            turn.items
                .retain(|item| known.insert(item.id().to_string()));
            if !turn.items.is_empty() {
                inserted
                    .entry(turn.id)
                    .or_default()
                    .extend(turn.items.iter().map(|item| item.id().to_string()));
            }
            retained.items.splice(0..0, turn.items);
        } else {
            if !turn.items.is_empty() {
                inserted
                    .entry(turn.id.clone())
                    .or_default()
                    .extend(turn.items.iter().map(|item| item.id().to_string()));
            }
            older.push(turn);
        }
    }
    current.splice(0..0, older);
    inserted
}

#[cfg(test)]
#[path = "history_pagination_tests.rs"]
mod tests;

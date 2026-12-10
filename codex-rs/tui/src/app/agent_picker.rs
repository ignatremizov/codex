//! Root-scoped background refresh for the agent picker.

use super::agent_navigation::AgentPickerThreadVisibility;
use super::app_server_event_targets::ServerNotificationThreadTarget;
use super::app_server_event_targets::server_notification_thread_target;
use super::sidebar_subagents::PendingLink;
use super::*;
use crate::app_event::AgentPickerRefresh;
use crate::app_server_session::load_agent_aliases;
use crate::app_server_session::load_agent_queued_turns;
use crate::multi_agents::CollabAgentHistoryCell;
use crate::multi_agents::CollabHistoryCell;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadStatus;
use std::collections::HashSet;

pub(super) const AGENT_PICKER_VIEW_ID: &str = "agent-picker";
const AGENT_PICKER_PAGE_SIZE: u32 = 100;
const AGENT_PICKER_MAX_THREADS: usize = 1_000;

impl ThreadView {
    pub(super) fn refresh_collab_rows(&mut self, mut overlay: Option<&mut Overlay>) -> bool {
        let cells = &mut self.transcript_cells;
        let mut changed = false;
        for index in 0..cells.len() {
            let cell = cells[index].as_any();
            let metadata = |id| self.chat_widget.collab_agent_metadata(id);
            let replacement: Option<Arc<dyn HistoryCell>> =
                if let Some(cell) = cell.downcast_ref::<CollabHistoryCell>() {
                    cell.refreshed(metadata)
                        .map(|cell| Arc::new(cell) as Arc<dyn HistoryCell>)
                } else if let Some(cell) = cell.downcast_ref::<CollabAgentHistoryCell>() {
                    cell.with_refreshed_agent_metadata(|id| Some(metadata(id)))
                        .map(|cell| Arc::new(cell) as Arc<dyn HistoryCell>)
                } else {
                    None
                };
            let Some(replacement) = replacement else {
                continue;
            };
            let range = index..index + 1;
            self.transcript_view
                .replace_range(cells, range.clone(), &replacement);
            self.native_history
                .consolidate(&cells[range.clone()], &replacement);
            if let Some(overlay) = overlay
                .as_deref_mut()
                .and_then(Overlay::active_transcript_mut)
            {
                overlay.consolidate_cells(range, Arc::clone(&replacement));
            }
            cells[index] = replacement;
            changed = true;
        }
        changed
    }
}

impl App {
    pub(super) fn prepare_collab_history(
        &mut self,
        app_server: &AppServerSession,
        cell: &mut dyn HistoryCell,
    ) {
        let Some(cell) = cell.as_any_mut().downcast_mut::<CollabHistoryCell>() else {
            return;
        };
        // A refresh can finish between queuing and inserting a history cell.
        if let Some(updated) = cell.refreshed(|id| self.chat_widget.collab_agent_metadata(id)) {
            *cell = updated;
        }
        if !self.reconnect.offline
            && let Some(root) = self.primary_thread_id
            && cell.needs_names()
            && (self.initial_history_replay_buffer.is_some()
                || !self.threads.agent_navigation.queue_picker_refresh(root))
        {
            self.refresh_agent_picker_threads(app_server, root);
        }
    }

    pub(super) fn refresh_collab_history(&mut self) {
        let mut changed = false;
        let selected = self.thread_views.current_key();
        let metadata = Arc::clone(&self.chat_widget.collab_agent_metadata);
        for (key, view) in self
            .thread_views
            .iter_including_voice_mut(&mut self.background_voice)
        {
            if let (Some(selected), Some(key)) = (selected, key)
                && key.backend_id != selected.backend_id
            {
                continue;
            }
            if view.parked.is_none() || key == selected {
                view.chat_widget.collab_agent_metadata = Arc::clone(&metadata);
            }
            changed |= view.refresh_collab_rows(self.overlay.as_mut().filter(|_| key == selected));
        }
        if changed {
            self.chat_widget.request_redraw();
        }
    }

    pub(super) fn apply_primary_agent_aliases(
        &mut self,
        aliases: Vec<codex_app_server_protocol::AgentAlias>,
    ) {
        let rows = aliases.clone();
        self.threads.agent_navigation.replace_aliases(aliases);
        for alias in rows {
            let Ok(thread_id) = ThreadId::from_string(&alias.thread_id) else {
                continue;
            };
            let is_known_open = self.current_displayed_thread_id() == Some(thread_id)
                || self
                    .threads
                    .thread_event_channels
                    .get(&thread_id)
                    .is_some_and(|channel| channel.attachment() == ThreadEventAttachment::Live)
                || self
                    .threads
                    .agent_navigation
                    .get(&thread_id)
                    .is_some_and(|entry| !entry.is_closed);
            let is_closed =
                alias.state != codex_app_server_protocol::AgentAliasState::Active || !is_known_open;
            self.upsert_agent_picker_thread_without_sync(
                thread_id,
                alias.nickname,
                /*agent_role*/ None,
                is_closed,
            );
        }
        self.threads.agent_navigation.order_by_agent_ref();
        self.sync_active_agent_label();
    }

    pub(super) async fn refresh_primary_agent_aliases(&mut self, app_server: &AppServerSession) {
        let Some(primary_thread_id) = self.primary_thread_id else {
            return;
        };
        match app_server.agent_aliases(primary_thread_id).await {
            Ok(aliases) => self.apply_primary_agent_aliases(aliases),
            Err(err) => {
                tracing::warn!(%err, "failed to refresh durable agent aliases");
            }
        }
        self.refresh_primary_agent_queue(app_server).await;
    }

    pub(super) fn refresh_agent_picker_threads(
        &mut self,
        app_server: &AppServerSession,
        root: ThreadId,
    ) {
        let Some(request_id) = self.threads.agent_navigation.begin_picker_refresh(root) else {
            return;
        };
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let aliases = match load_agent_aliases(&request_handle, root).await {
                    Ok(aliases) => Some(aliases),
                    Err(error) => {
                        tracing::debug!(%error, "durable agent aliases unavailable");
                        None
                    }
                };
                let queued = match load_agent_queued_turns(&request_handle, root).await {
                    Ok(queued) => Some(queued),
                    Err(error) => {
                        tracing::debug!(%error, "agent queue unavailable");
                        None
                    }
                };
                let agent_root_thread_id = aliases
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .find(|alias| {
                        alias.agent_ref == "1"
                            && alias.state
                                != codex_app_server_protocol::AgentAliasState::Transferred
                    })
                    .and_then(|alias| ThreadId::from_string(&alias.thread_id).ok())
                    .unwrap_or(root);
                let mut refresh = AgentPickerRefresh {
                    aliases,
                    queued,
                    ..Default::default()
                };
                for archived in [false, true] {
                    let mut cursor = None;
                    let mut seen_cursors = HashSet::new();
                    let mut listed = 0;
                    while listed < AGENT_PICKER_MAX_THREADS && seen_cursors.insert(cursor.clone()) {
                        let page = match request_handle
                            .request_typed::<ThreadListResponse>(ClientRequest::ThreadList {
                                request_id: RequestId::String(Uuid::new_v4().to_string()),
                                params: ThreadListParams {
                                    include_attached_threads: false,
                                    current_account_only: false,
                                    included_thread_ids: None,
                                    excluded_thread_ids: None,
                                    attached_to_thread_id: None,
                                    originators: None,
                                    cursor,
                                    limit: Some(AGENT_PICKER_PAGE_SIZE),
                                    sort_key: None,
                                    sort_direction: Some(SortDirection::Desc),
                                    model_providers: Some(vec![]),
                                    source_kinds: None,
                                    archived: Some(archived),
                                    section_id: None,
                                    project_id: None,
                                    cwd: None,
                                    use_state_db_only: true,
                                    search_term: None,
                                    parent_thread_id: None,
                                    ancestor_thread_id: Some(agent_root_thread_id.to_string()),
                                },
                            })
                            .await
                        {
                            Ok(page) => page,
                            Err(err) if !archived && listed == 0 => return Err(err.to_string()),
                            Err(err) => {
                                tracing::warn!(%err, archived, "incomplete agent picker refresh");
                                break;
                            }
                        };
                        let page_threads: Vec<_> = page
                            .data
                            .into_iter()
                            .take(AGENT_PICKER_MAX_THREADS - listed)
                            .collect();
                        listed += page_threads.len();
                        if archived {
                            for thread in page_threads {
                                if let Ok(id) = ThreadId::from_string(&thread.id) {
                                    refresh.archived_threads.insert(
                                        id,
                                        crate::multi_agents::AgentMetadata {
                                            agent_nickname: thread.agent_nickname,
                                            agent_role: thread.agent_role,
                                            ..Default::default()
                                        },
                                    );
                                }
                            }
                        } else {
                            refresh.threads.extend(page_threads);
                        }
                        let Some(next_cursor) = page.next_cursor else {
                            break;
                        };
                        cursor = Some(next_cursor);
                    }
                }
                refresh.threads.reverse();
                match request_handle
                    .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
                        request_id: RequestId::String(Uuid::new_v4().to_string()),
                        params: ThreadReadParams {
                            thread_id: agent_root_thread_id.to_string(),
                            include_turns: false,
                        },
                    })
                    .await
                {
                    Ok(response)
                        if !refresh
                            .threads
                            .iter()
                            .any(|thread| thread.id == response.thread.id) =>
                    {
                        refresh.threads.insert(0, response.thread);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            thread_id = %agent_root_thread_id,
                            "failed to refresh agent picker root metadata"
                        );
                    }
                }
                Ok(refresh)
            }
            .await;

            app_event_tx.send(AppEvent::AgentPickerThreadsLoaded {
                primary_thread_id: root,
                request_id,
                result,
            });
        });
    }

    pub(super) fn apply_agent_picker_thread_refresh(
        &mut self,
        app_server: &AppServerSession,
        root: ThreadId,
        request_id: Uuid,
        result: Result<AgentPickerRefresh, String>,
    ) -> Option<PendingLink> {
        let completion = self
            .threads
            .agent_navigation
            .finish_picker_refresh(root, request_id)?;
        let pending_link = self
            .threads
            .sidebars
            .get_mut(&Some(root))
            .and_then(|pane| pane.agents.pending_link.take());
        if self.primary_thread_id != Some(root) {
            return None;
        }
        let refresh = match result {
            Ok(refresh) => refresh,
            Err(err) => {
                tracing::warn!(%err, "failed to refresh agent picker descendants");
                AgentPickerRefresh::default()
            }
        };
        if !completion.aliases_changed
            && let Some(aliases) = refresh.aliases
        {
            self.apply_primary_agent_aliases(aliases);
        }
        if let Some(queued) = refresh.queued {
            self.apply_primary_agent_queue(queued);
        }
        for thread in refresh.threads {
            let Ok(thread_id) = ThreadId::from_string(&thread.id) else {
                continue;
            };
            let sidebar_agent = self.confirm_sidebar_agent(root, thread_id);
            if !completion.visibility_changed_threads.contains(&thread_id) {
                self.update_agent_picker_thread_visibility(
                    thread_id,
                    AgentPickerThreadVisibility::Visible,
                );
            }
            let live = self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_some_and(|channel| channel.attachment() == ThreadEventAttachment::Live);
            let previous = self.threads.agent_navigation.get(&thread_id);
            let alias = self.threads.agent_navigation.alias(thread_id);
            let newer_status = completion.liveness_changed_threads.contains(&thread_id);
            let has_active_alias = alias.is_some_and(|alias| {
                alias.state == codex_app_server_protocol::AgentAliasState::Active
            });
            let is_closed = alias.is_some_and(|alias| {
                alias.state != codex_app_server_protocol::AgentAliasState::Active
            }) || if newer_status {
                previous.is_some_and(|entry| entry.is_closed)
            } else {
                !live && matches!(thread.status, ThreadStatus::NotLoaded)
            };
            if !is_closed
                && !has_active_alias
                && let Some(closed) = previous.filter(|entry| entry.is_closed)
            {
                // The child may have closed while discovery was in flight. Its name is
                // still useful, even though the list cannot reopen it.
                if closed.agent_nickname.is_none() && thread.agent_nickname.is_some() {
                    let role = closed.agent_role.clone().or(thread.agent_role);
                    self.upsert_agent_picker_thread(
                        thread_id,
                        thread.agent_nickname,
                        role,
                        /*is_closed*/ true,
                    );
                }
                continue;
            }
            let agent_path = crate::app_server_session::source_agent_path(&thread.source);
            let parent_thread_id = crate::app_server_session::thread_parent_thread_id(&thread);
            let agent_nickname = self.threads.agent_navigation.authoritative_nickname(
                thread_id,
                thread
                    .agent_nickname
                    .or_else(|| previous.and_then(|entry| entry.agent_nickname.clone())),
            );
            let agent_role = thread
                .agent_role
                .or_else(|| previous.and_then(|entry| entry.agent_role.clone()));
            if matches!(
                thread.source,
                codex_app_server_protocol::SessionSource::SubAgent(_)
            ) {
                self.threads.agent_navigation.mark_subagent(thread_id);
            }
            self.upsert_agent_picker_thread(thread_id, agent_nickname, agent_role, is_closed);
            self.threads
                .agent_navigation
                .set_agent_path(thread_id, agent_path);
            self.threads
                .agent_navigation
                .set_parent_thread_id(thread_id, parent_thread_id);
            if !live && !newer_status {
                // A picker snapshot has no exact-turn authority over subscriptions.
                self.threads
                    .agent_navigation
                    .update_visual_status(thread_id, &thread.status);
            }
            if sidebar_agent && !live && !newer_status {
                self.seed_discovered_sidebar_agent(root, thread_id, &thread.status);
            }
        }
        for (thread_id, metadata) in refresh.archived_threads {
            // Archived children can label old rows without joining the picker.
            if metadata.agent_nickname.is_some()
                && self
                    .chat_widget
                    .collab_agent_metadata(thread_id)
                    .agent_nickname
                    .is_none()
            {
                self.chat_widget.set_collab_agent_metadata(
                    thread_id,
                    metadata.agent_nickname,
                    metadata.agent_role,
                );
            }
            if !completion.visibility_changed_threads.contains(&thread_id) {
                self.update_agent_picker_thread_visibility(
                    thread_id,
                    AgentPickerThreadVisibility::Hidden,
                );
            }
        }
        self.threads
            .agent_navigation
            .prune_untracked_picker_exclusions();
        self.threads.agent_navigation.order_by_agent_ref();

        self.refresh_collab_history();
        self.refresh_agent_picker();
        self.chat_widget.request_redraw();
        let mut pending_link = pending_link.filter(|link| link.backend == app_server.backend_id());
        if completion.follow_up_requested {
            if pending_link
                .as_ref()
                .is_some_and(|link| !self.is_confirmed_sidebar_agent(root, link.agent))
                && let Some(pane) = self.threads.sidebars.get_mut(&Some(root))
            {
                pane.agents.pending_link = pending_link.take();
            }
            self.refresh_agent_picker_threads(app_server, root);
        }
        pending_link.filter(|link| self.is_confirmed_sidebar_agent(root, link.agent))
    }

    pub(super) fn set_agent_picker_thread_visibility(
        &mut self,
        thread_id: ThreadId,
        visibility: AgentPickerThreadVisibility,
    ) {
        self.update_agent_picker_thread_visibility(thread_id, visibility);
        self.refresh_agent_picker();
    }

    fn update_agent_picker_thread_visibility(
        &mut self,
        thread_id: ThreadId,
        visibility: AgentPickerThreadVisibility,
    ) {
        if matches!(visibility, AgentPickerThreadVisibility::Hidden)
            && let Some(channel) = self.threads.thread_event_channels.get_mut(&thread_id)
        {
            channel.mark_replay_only();
        }
        self.threads
            .agent_navigation
            .set_picker_thread_visibility(thread_id, visibility);
    }

    pub(super) fn handle_agent_picker_visibility_notification(
        &mut self,
        app_server: &AppServerSession,
        notification: &ServerNotification,
    ) {
        let Some(visibility) = AgentPickerThreadVisibility::for_notification(notification) else {
            return;
        };
        let ServerNotificationThreadTarget::Thread(thread_id) =
            server_notification_thread_target(notification)
        else {
            return;
        };
        let refresh_uncached_thread = matches!(visibility, AgentPickerThreadVisibility::Visible)
            && self.threads.agent_navigation.get(&thread_id).is_none();
        self.set_agent_picker_thread_visibility(thread_id, visibility);
        if refresh_uncached_thread
            && let Some(primary_thread_id) = self.primary_thread_id
            && !self
                .threads
                .agent_navigation
                .queue_picker_refresh(primary_thread_id)
        {
            self.refresh_agent_picker_threads(app_server, primary_thread_id);
        }
    }

    pub(super) fn selected_agent_picker_thread_id(&self) -> Option<ThreadId> {
        self.chat_widget
            .selected_index_for_present_view(AGENT_PICKER_VIEW_ID)
            .and_then(|index| {
                self.threads
                    .agent_navigation
                    .picker_row_ids
                    .get(index)
                    .copied()
            })
    }

    /// Keep the approval notice and any open picker in sync with the same navigation state.
    pub(super) fn refresh_agent_picker(&mut self) -> bool {
        self.sync_active_agent_label();
        let pending = self
            .threads
            .agent_navigation
            .pending_approval_threads()
            .map(|id| self.thread_label(id))
            .collect();
        self.chat_widget.set_pending_thread_approvals(pending);
        if !self.chat_widget.has_active_modal() {
            return false;
        }
        let selected = self.selected_agent_picker_thread_id();
        let params = self.agent_picker_selection_view_params(selected);
        self.chat_widget
            .replace_selection_view_if_present(AGENT_PICKER_VIEW_ID, params)
    }
}

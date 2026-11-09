//! Lazy revival of replay-only threads before live thread operations.
//!
//! Selecting a closed subagent intentionally remains a read-only transcript operation. The first
//! operation that needs a live thread revives the persisted app-server thread, updates the existing
//! replay channel in place, and then lets normal thread routing submit the preserved operation.

use super::*;
use crate::chatwidget::ReadOnlyThread;
use crate::chatwidget::ThreadInputStateRestoreMode;

impl App {
    /// Only live commands revive a closed thread; observation and stale replies never do.
    pub(super) async fn prepare_replay_only_thread_op(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        op: &AppCommand,
    ) -> bool {
        let needs_live_thread = match op {
            AppCommand::UserTurn { .. }
            | AppCommand::Compact
            | AppCommand::Continue
            | AppCommand::Review { .. }
            | AppCommand::RunUserShellCommand { .. }
            | AppCommand::ActivateMcpServer { .. }
            | AppCommand::CleanBackgroundTerminals
            | AppCommand::TerminateBackgroundTerminal { .. }
            | AppCommand::OverrideTurnContext { .. }
            | AppCommand::ApproveGuardianDeniedAction { .. }
            | AppCommand::Interrupt => true,
            AppCommand::RealtimeConversationStart {
                thread_id: realtime_thread_id,
                ..
            }
            | AppCommand::RealtimeConversationStop {
                thread_id: realtime_thread_id,
            } => *realtime_thread_id == thread_id,
            AppCommand::RealtimeConversationSpeech {
                thread_id: realtime_thread_id,
                attempt_id,
                input_generation,
                delivery_id,
                ..
            } => {
                let widget = self.submission_widget(Some(*realtime_thread_id));
                *realtime_thread_id == thread_id
                    && widget.has_pending_realtime_speech(*delivery_id)
                    && widget.is_current_realtime_attempt(
                        *realtime_thread_id,
                        *attempt_id,
                        *input_generation,
                    )
            }
            AppCommand::ListSkills { .. }
            | AppCommand::ReloadUserConfig
            | AppCommand::SetThreadName { .. }
            | AppCommand::ExecApproval { .. }
            | AppCommand::PatchApproval { .. }
            | AppCommand::ResolveElicitation { .. }
            | AppCommand::ResolveUserVerification { .. }
            | AppCommand::UserInputAnswer { .. }
            | AppCommand::RequestPermissionsResponse { .. } => false,
        };
        if !needs_live_thread {
            return true;
        }
        let viewed_revision = app_server.unread_revisions.get(&thread_id).cloned();
        if let Err(error) = self.resume_replay_only_thread(app_server, thread_id).await {
            let external_writer = crate::app_server_session::is_active_writer_error(&error);
            if external_writer {
                self.ensure_thread_channel(thread_id).mark_external_writer();
                // Resume reads fresh metadata before it attempts to attach. A conflict leaves
                // the displayed transcript unchanged; only its original revision was viewed.
                if let Some(revision) = viewed_revision {
                    app_server.unread_revisions.insert(thread_id, revision);
                } else {
                    app_server.unread_revisions.remove(&thread_id);
                }
                app_server.freeze_viewed_receipt(thread_id);
            }
            let widget = self.submission_widget(op.realtime_thread_id());
            if let AppCommand::RealtimeConversationSpeech { delivery_id, .. } = op {
                widget.restore_undelivered_realtime_speech(*delivery_id);
            }
            if let AppCommand::RealtimeConversationStart { thread_id, .. }
            | AppCommand::RealtimeConversationStop { thread_id } = op
                && widget.thread_id() == Some(*thread_id)
            {
                widget
                    .record_realtime_failure(crate::chatwidget::RealtimeFailureCause::LocalRequest);
                widget.reset_realtime_conversation();
            }
            if widget.thread_id() == Some(thread_id) {
                // Preserve pending prompts and attachments in the existing manual-recovery
                // queue. Do not drain the next queued prompt into another failed resume.
                if external_writer {
                    widget.show_read_only_thread(ReadOnlyThread::ExternalWriter);
                } else {
                    widget.pause_unavailable_thread();
                }
            }
            let retry = if external_writer {
                "close the other app and press R to retry."
            } else {
                "reopen the parent conversation and retry."
            };
            widget.add_error_message(format!(
                "Failed to resume agent thread: {error}. No operation was sent. Your input is preserved; {retry}"
            ));
            return false;
        }
        true
    }

    pub(super) async fn resume_replay_only_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<()> {
        if (self.chat_widget.thread_id() == Some(thread_id)
            && self.chat_widget.direct_input_is_blocked())
            || self.thread_unavailable(thread_id)
            || self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_some_and(|channel| {
                    channel.attachment() == ThreadEventAttachment::ExternalWriter
                })
        {
            color_eyre::eyre::bail!("this conversation is read-only or unavailable");
        }
        let is_replay_only_channel = self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .is_some_and(|channel| channel.attachment() == ThreadEventAttachment::ReplayOnly);
        let is_closed_agent = self
            .threads
            .agent_navigation
            .get(&thread_id)
            .is_some_and(|entry| entry.is_closed);
        if !is_replay_only_channel && !is_closed_agent {
            return Ok(());
        }
        if self
            .thread_backend_id(thread_id)
            .is_some_and(|owner| owner != app_server.backend_id())
        {
            color_eyre::eyre::bail!("this conversation belongs to a different app-server");
        }

        let AppServerStartedThread {
            session,
            turns,
            is_subagent,
            ..
        } = app_server
            .resume_thread(
                &self.local_settings,
                self.config.clone(),
                thread_id,
                crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
            )
            .await?;
        if is_subagent {
            self.threads.agent_navigation.mark_subagent(thread_id);
        }
        let is_running = turns
            .last()
            .is_some_and(|turn| matches!(turn.status, TurnStatus::InProgress));

        let is_active = self.active_thread_id() == Some(thread_id);
        {
            let channel = self.ensure_thread_channel(thread_id);
            channel.mark_live();
            let mut store = channel.store.lock().await;
            store.set_session(session.clone(), turns);
            store.rebase_buffer_after_session_refresh();
        }

        if is_active && self.chat_widget.thread_id() == Some(thread_id) {
            let input = self.chat_widget.capture_thread_input_state();
            self.chat_widget.handle_thread_session_quiet(session);
            self.app_event_tx.send(AppEvent::RefreshScheduledInput(
                self.thread_view_key(thread_id),
            ));
            self.chat_widget.restore_thread_input_state(
                input,
                ThreadInputStateRestoreMode {
                    preserve_in_flight_turn: true,
                },
            );
        }

        if let Some(entry) = self.threads.agent_navigation.get(&thread_id).cloned() {
            self.upsert_agent_picker_thread(
                thread_id,
                entry.agent_nickname,
                entry.agent_role,
                /*is_closed*/ false,
            );
            self.threads
                .agent_navigation
                .set_running(thread_id, is_running);
            self.sync_active_agent_label();
        }

        Ok(())
    }
}

//! Graceful quit stops the owning task; explicit disconnect only detaches the client.

use super::*;

impl App {
    pub(super) async fn handle_exit_mode(
        &mut self,
        app_server: &mut AppServerSession,
        mode: ExitMode,
    ) -> AppRunControl {
        if mode == ExitMode::Disconnect && app_server.uses_embedded_app_server() {
            self.chat_widget.add_error_message(
                "Cannot disconnect: this TUI owns its embedded server, so exiting cannot leave work running. Use /quit to stop and unload the task."
                    .to_string(),
            );
            return AppRunControl::Continue;
        }
        let mut cloud_disconnect = false;
        if matches!(
            mode,
            ExitMode::ShutdownFirst | ExitMode::ShutdownAfterInterrupt
        ) {
            let root = self
                .agent_root_thread_id()
                .or(self.primary_thread_id)
                .or(self.current_displayed_thread_id())
                .or(self.chat_widget.thread_id());
            self.pending_shutdown_exit_thread_id = root;
            if let Some(root) = root {
                let owner = self
                    .thread_backend_id(root)
                    .unwrap_or(app_server.backend_id());
                let handle = if owner == app_server.backend_id() {
                    Some(app_server.request_handle())
                } else {
                    self.backend_registry.request_handle(owner)
                };
                let result = match handle {
                    Some(AppServerRequestHandle::Cloud(_)) => {
                        cloud_disconnect = true;
                        if owner == app_server.backend_id() {
                            self.shutdown_current_thread(app_server).await;
                        }
                        Ok(())
                    }
                    Some(handle) => crate::app_server_session::unload_thread(&handle, root).await,
                    None => Err(color_eyre::eyre::eyre!(
                        "the owning app server is disconnected"
                    )),
                };
                if let Err(error) = result {
                    self.pending_shutdown_exit_thread_id = None;
                    self.chat_widget.restore_composer_after_failed_shutdown();
                    self.chat_widget.add_error_message(format!(
                        "Could not unload this task: {error:#}. Some runtimes may already be stopped and retained for retry. Retry /quit, or use /disconnect with a shared server."
                    ));
                    return AppRunControl::Continue;
                }
            }
            if !self.threads.side_threads.is_empty()
                && tokio::time::timeout(
                    super::event_dispatch::SHUTDOWN_FIRST_EXIT_TIMEOUT,
                    self.shutdown_side_threads(app_server, /*root*/ None),
                )
                .await
                .is_err()
            {
                tracing::warn!("timed out waiting for side-conversation shutdown");
            }
        }

        // A denied unload/disconnect must not cancel client-owned tools. Once the server
        // acknowledges shutdown, or explicit detach is accepted, clean up their local tasks.
        self.chat_widget.cancel_dictation();
        self.reconnect.cloud_resume = None;
        // Voice may be parked in another widget. Retire the App-owned conversation
        // through its actual owner, not whichever agent happens to be selected.
        self.stop_realtime_conversation(app_server).await;
        for (_, task) in std::mem::take(&mut self.threads.dynamic_tool_tasks) {
            if ThreadId::from_string(&task.source)
                .is_ok_and(|id| self.threads.overview.pending_archives.contains_key(&id))
            {
                continue;
            }
            let response = crate::dynamic_tools::failure_response(
                "TUI disconnected while handling a dynamic tool call",
            );
            self.queue_tool_reply(task, response);
        }
        let pending = std::mem::take(&mut self.pending_tool_replies);
        let _ = pending.send(());
        let _ = tokio::time::timeout(Duration::from_secs(/*secs*/ 3), pending.closed()).await;
        self.pending_shutdown_exit_thread_id = None;
        AppRunControl::Exit(match mode {
            ExitMode::ShutdownFirst | ExitMode::ShutdownAfterInterrupt if cloud_disconnect => {
                ExitReason::Disconnected
            }
            ExitMode::ShutdownFirst => ExitReason::UserRequested,
            ExitMode::ShutdownAfterInterrupt => ExitReason::TurnInterrupted,
            ExitMode::Disconnect | ExitMode::Immediate => ExitReason::Disconnected,
        })
    }
}

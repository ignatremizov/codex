//! Provider admission failures keep history readable and drafts recoverable.

use super::*;
use codex_app_server_protocol::ModelProviderError;

impl ChatWidget {
    pub(super) fn provider_error_message(&self, error: &ModelProviderError) -> String {
        let provider_name = |id: &str| {
            self.config
                .model_providers
                .get(id)
                .filter(|provider| !provider.name.trim().is_empty())
                .map(|provider| provider.name.clone())
                .unwrap_or_else(|| id.to_string())
        };
        match error {
            ModelProviderError::ModelProviderMismatch {
                model_provider,
                current_model_provider,
            } => {
                let provider = provider_name(model_provider);
                let current = provider_name(current_model_provider);
                format!(
                    "This chat uses {provider}, but Codex now uses {current}, so this chat is read-only."
                )
            }
            ModelProviderError::ModelProviderNotConfigured { model_provider } => {
                let provider = provider_name(model_provider);
                format!(
                    "This chat uses model provider “{provider}”, which is no longer configured. Restore this provider’s configuration to continue."
                )
            }
            ModelProviderError::ModelProviderPolicyConflict {
                model_provider,
                required_model_provider,
            } if model_provider != required_model_provider => {
                let provider = provider_name(model_provider);
                let required = provider_name(required_model_provider);
                format!(
                    "This chat uses model provider “{provider}”, but your organization requires “{required}”. Contact your administrator or start a new chat using the required provider."
                )
            }
            ModelProviderError::ModelProviderPolicyConflict { .. } => error.to_string(),
        }
    }

    pub(crate) fn has_provider_error(&self) -> bool {
        self.provider_error.is_some()
    }

    /// Blocks local input for an unavailable writer or provider, or a parent-controlled thread.
    pub(crate) fn direct_input_is_blocked(&self) -> bool {
        self.is_read_only_view() || self.has_provider_error() || self.parent_controls_input
    }

    /// Reject a local mutation with the reason for the current input quarantine.
    pub(super) fn reject_blocked_input(&mut self) -> bool {
        let message = if let Some(error) = &self.provider_error {
            self.provider_error_message(error)
        } else if let Some(reason) = self.read_only_thread {
            reason.message().to_string()
        } else if self.parent_controls_input {
            "Send input to this subagent through its parent.".to_string()
        } else {
            return false;
        };
        self.add_error_message(message);
        true
    }

    pub(crate) fn show_provider_error(
        &mut self,
        error: ModelProviderError,
        rejected_message_id: Option<&str>,
    ) {
        self.provider_error = Some(error);
        self.input_queue.suppress_queue_autosend = true;
        self.input_queue.recovered_queue = true;
        if let Some(client_id) = rejected_message_id {
            if self.input_queue.user_turn_pending_start
                && self.input_queue.pending_user_message_client_id.as_deref() == Some(client_id)
            {
                self.input_queue.user_turn_pending_start = false;
                if let Some(prompt) = self.safety_buffering_prompt.take() {
                    self.input_queue
                        .queued_user_messages
                        .push_front(QueuedUserMessage {
                            source: self.safety_buffering_source,
                            ..QueuedUserMessage::from(prompt)
                        });
                    self.input_queue
                        .queued_user_message_history_records
                        .push_front(UserMessageHistoryRecord::UserMessageText);
                }
            } else if let Some(index) = self
                .input_queue
                .pending_steers
                .iter()
                .position(|steer| steer.client_id == client_id)
                && let Some(steer) = self.input_queue.pending_steers.remove(index)
            {
                self.input_queue
                    .rejected_steers_queue
                    .push_back(steer.user_message);
                self.input_queue
                    .rejected_steer_sources
                    .push_back(steer.source);
                self.input_queue
                    .rejected_steer_history_records
                    .push_back(steer.history_record);
            }
            self.update_task_running_state();
        }
        self.bottom_pane.block_composer_input_until_replaced();
        self.refresh_pending_input_preview();
        self.request_redraw();
    }
}

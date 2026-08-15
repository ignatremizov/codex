//! Live model-authored response-observation projection for the `/agent` picker.

use codex_app_server_protocol::AgentResponseHandling;

use super::agent_observation_display::AgentResponseObservationBinding;
use super::*;

impl App {
    /// Tracks live model-authored response observation without restoring transcript state.
    ///
    /// The picker cache is observer-relative because a sibling's subscription must not appear as
    /// the active thread's policy. Resume policies remain visible when the target is already
    /// terminal because they bind to its next admitted turn; spawn and send policies are consumed
    /// when their admitted target turn has already reached a final status.
    pub(super) fn cache_collab_response_observation_for_notification(
        &mut self,
        notification: &ServerNotification,
    ) {
        let ServerNotification::ItemCompleted(notification) = notification else {
            return;
        };
        let ThreadItemPayload::CollabAgentToolCall {
            tool,
            status,
            observe_commentary,
            wake_on_completion,
            sender_thread_id,
            receiver_thread_ids,
            agents_states,
            ..
        } = &notification.item.payload
        else {
            return;
        };
        let observer = ThreadId::from_string(sender_thread_id)
            .ok()
            .filter(|observer| observer.to_string() == notification.thread_id);
        let response_handling = match (*observe_commentary, *wake_on_completion) {
            (Some(false), Some(false)) | (None, Some(false) | None) => None,
            (None, Some(true)) => Some(AgentResponseHandling::Wake),
            (Some(true), Some(false)) => Some(AgentResponseHandling::Commentary),
            (Some(false), Some(true)) => Some(AgentResponseHandling::Wake),
            (Some(true), Some(true)) => Some(AgentResponseHandling::CommentaryWake),
            (Some(false), None) => Some(AgentResponseHandling::Presentation),
            (Some(true), None) => Some(AgentResponseHandling::CommentaryPresentation),
        };
        let records_observation = (observe_commentary.is_some()
            || *wake_on_completion == Some(true))
            && matches!(
                tool,
                codex_app_server_protocol::CollabAgentTool::SpawnAgent
                    | codex_app_server_protocol::CollabAgentTool::SendInput
                    | codex_app_server_protocol::CollabAgentTool::ResumeAgent
            )
            && matches!(
                status,
                codex_app_server_protocol::CollabAgentToolCallStatus::Completed
            );
        let resume_binds_next_turn = matches!(
            tool,
            codex_app_server_protocol::CollabAgentTool::ResumeAgent
        );

        for receiver_thread_id in receiver_thread_ids {
            let Ok(target) = ThreadId::from_string(receiver_thread_id) else {
                continue;
            };
            let target_is_final = agents_states.get(receiver_thread_id).is_some_and(|state| {
                matches!(
                    &state.status,
                    codex_app_server_protocol::CollabAgentStatus::Interrupted
                        | codex_app_server_protocol::CollabAgentStatus::Completed
                        | codex_app_server_protocol::CollabAgentStatus::Errored
                        | codex_app_server_protocol::CollabAgentStatus::Shutdown
                        | codex_app_server_protocol::CollabAgentStatus::NotFound
                )
            });
            if records_observation
                && (!target_is_final || resume_binds_next_turn)
                && let Some(observer) = observer
            {
                let binding = if target_is_final {
                    AgentResponseObservationBinding::NextTurn
                } else {
                    AgentResponseObservationBinding::Bound
                };
                self.threads.agent_navigation.note_response_observation(
                    observer,
                    target,
                    binding,
                    response_handling,
                );
            }
            // A tool result can describe an older target turn. Only the target's own
            // matched lifecycle notification may retire its current running state.
        }
    }
}

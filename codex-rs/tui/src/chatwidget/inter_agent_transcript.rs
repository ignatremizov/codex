//! Incoming communication is transcript content, not completion of the local assistant stream.

use super::*;

pub(super) fn is_inter_agent_message(item: &ThreadItemPayload) -> bool {
    matches!(
        item,
        ThreadItemPayload::AgentMessage {
            inter_agent_source: Some(_),
            ..
        }
    )
}

impl ChatWidget {
    pub(crate) fn collab_agent_message_history_cell(
        &self,
        item: &ThreadItemPayload,
    ) -> Option<multi_agents::CollabAgentHistoryCell> {
        let ThreadItemPayload::AgentMessage {
            id,
            text,
            phase,
            inter_agent_source,
            attribution,
            ..
        } = item
        else {
            return None;
        };
        let preview_lines = self.local_settings.tui.agent_response_preview_lines;
        if inter_agent_source.is_some() {
            multi_agents::background_commentary_history_cell_from_agent_message(
                id,
                text,
                phase.as_ref(),
                preview_lines,
                |thread_id| self.collab_agent_metadata(thread_id),
            )
        } else {
            multi_agents::background_completion_history_cell_from_agent_message(
                id,
                text,
                phase.as_ref(),
                attribution.as_ref(),
                preview_lines,
                |thread_id| self.collab_agent_metadata(thread_id),
            )
        }
    }

    pub(super) fn on_inter_agent_message(&mut self, item: ThreadItemPayload, from_replay: bool) {
        if let Some(cell) = self.collab_agent_message_history_cell(&item) {
            if from_replay {
                self.on_collab_event(cell);
            } else {
                self.on_async_agent_notice(cell);
            }
            return;
        }
        let ThreadItemPayload::AgentMessage {
            text,
            phase,
            inter_agent_source: Some(_),
            ..
        } = item
        else {
            return;
        };
        let context = self.thread_id.and_then(|thread_id| {
            crate::inline_visualization::InlineVisualizationContext::from_config(
                &self.config,
                thread_id,
            )
        });
        // Do not interpret assistant directives or mutate local-answer/question state.
        let cell = history_cell::AgentMarkdownCell::new_with_inline_visualizations_and_phase(
            text,
            self.config.cwd.as_path(),
            context,
            phase,
        );
        if from_replay {
            self.on_collab_event(cell);
        } else {
            self.on_async_agent_notice(cell);
        }
    }
}

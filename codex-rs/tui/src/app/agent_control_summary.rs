//! Canonical thread-state summaries for the `/agent` Overview pane.

use std::collections::HashMap;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserAgentControlAction;
use codex_app_server_protocol::UserAgentControlStatus;
use codex_app_server_protocol::UserAgentForkMode;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;
use codex_protocol::protocol::sub_agent_completion_status_from_response_item_id;

use super::ThreadBufferedEvent;
use super::ThreadEventStore;
use super::agent_preview::detailed_agent_preview;
use crate::chatwidget::ChatWidget;
use crate::multi_agents::SpawnRequestSummary;
use crate::multi_agents::parse_thread_id;
use crate::multi_agents::spawn_request_summary;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct AgentControlSummary {
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) task_preview: Option<String>,
    pub(super) response_preview: Option<String>,
    pub(super) received_preview: Option<(ThreadId, String)>,
    pub(super) running_for: Option<Duration>,
    pub(super) terminal_outcome: Option<AgentTerminalOutcome>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AgentTerminalOutcome {
    Completed,
    Interrupted,
    Errored,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct SpawnedAgentSettings {
    pub(super) fork_mode: Option<UserAgentForkMode>,
    pub(super) model_settings: Option<SpawnRequestSummary>,
}

impl AgentTerminalOutcome {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Errored => "errored",
        }
    }
}

impl AgentControlSummary {
    pub(super) fn from_store(store: &ThreadEventStore) -> Self {
        let model = store
            .session
            .as_ref()
            .map(|session| session.model.trim())
            .filter(|model| !model.is_empty())
            .map(ToOwned::to_owned);
        let reasoning_effort = store
            .session
            .as_ref()
            .and_then(|session| session.reasoning_effort.as_ref())
            .map(ToString::to_string);
        let task_preview = thread_items_newest_first(store).find_map(|item| match item {
            ThreadItemPayload::UserMessage { content, .. } => user_input_preview(content),
            _ => None,
        });
        let response_preview = thread_items_newest_first(store).find_map(|item| match item {
            ThreadItemPayload::AgentMessage {
                id,
                text,
                inter_agent_source: None,
                attribution: None,
                ..
            } if sub_agent_completion_status_from_response_item_id(id).is_none()
                && codex_protocol::protocol::agent_delivery_receipt_from_response_item_id(id)
                    .is_none()
                && !codex_protocol::protocol::is_attributed_agent_message_response_item_id(id) =>
            {
                detailed_agent_preview(text)
            }
            _ => None,
        });
        let received_preview = thread_items_newest_first(store).find_map(|item| match item {
            ThreadItemPayload::AgentMessage {
                id,
                attribution: Some(attribution),
                input,
                text,
                ..
            } if sub_agent_completion_status_from_response_item_id(id).is_none()
                && codex_protocol::protocol::agent_delivery_receipt_from_response_item_id(id)
                    .is_none() =>
            {
                let recipient = ThreadId::from_string(&attribution.recipient.thread_id).ok()?;
                if store
                    .session
                    .as_ref()
                    .is_none_or(|session| session.thread_id != recipient)
                {
                    return None;
                }
                Some((
                    ThreadId::from_string(&attribution.sender.thread_id).ok()?,
                    input
                        .as_deref()
                        .and_then(user_input_preview)
                        .or_else(|| detailed_agent_preview(text))?,
                ))
            }
            ThreadItemPayload::AgentMessage {
                id,
                text,
                phase: Some(codex_protocol::models::MessagePhase::Commentary),
                ..
            } if codex_protocol::protocol::is_attributed_agent_message_response_item_id(id) => {
                let (sender, text) =
                    codex_protocol::protocol::attributed_agent_message_transcript_parts(text)?;
                // Main's directed display copies are not messages received by Main.
                Some((
                    ThreadId::from_string(sender).ok()?,
                    detailed_agent_preview(text)?,
                ))
            }
            _ => None,
        });
        let running_for = active_turn_elapsed(store);
        let terminal_outcome = terminal_outcome(store);

        Self {
            model,
            reasoning_effort,
            task_preview,
            response_preview,
            received_preview,
            running_for,
            terminal_outcome,
        }
    }
}

pub(super) fn spawned_agent_settings(
    store: &ThreadEventStore,
) -> HashMap<ThreadId, SpawnedAgentSettings> {
    let mut settings: HashMap<ThreadId, SpawnedAgentSettings> = HashMap::new();
    for item in thread_items_newest_first(store) {
        match item {
            ThreadItemPayload::CollabAgentToolCall {
                tool: CollabAgentTool::SpawnAgent,
                status: CollabAgentToolCallStatus::Completed,
                receiver_thread_ids,
                ..
            } => {
                let Some(spawn_request) = spawn_request_summary(item) else {
                    continue;
                };
                for thread_id in receiver_thread_ids
                    .iter()
                    .filter_map(|id| parse_thread_id(id))
                {
                    settings
                        .entry(thread_id)
                        .or_default()
                        .model_settings
                        .get_or_insert_with(|| spawn_request.clone());
                }
            }
            ThreadItemPayload::UserAgentControl {
                action: UserAgentControlAction::Spawn,
                target_thread_id: Some(thread_id),
                fork_mode,
                status: UserAgentControlStatus::Succeeded,
                ..
            } => {
                let Some(thread_id) = parse_thread_id(thread_id) else {
                    continue;
                };
                let agent_settings = settings.entry(thread_id).or_default();
                if agent_settings.fork_mode.is_none() {
                    agent_settings.fork_mode = *fork_mode;
                }
                if agent_settings.model_settings.is_none() {
                    agent_settings.model_settings = spawn_request_summary(item);
                }
            }
            _ => {}
        }
    }
    settings
}

fn active_turn_elapsed(store: &ThreadEventStore) -> Option<Duration> {
    let active_turn_id = store.active_turn_id()?;
    let started_at = store
        .buffer
        .iter()
        .rev()
        .find_map(|event| match event {
            ThreadBufferedEvent::Notification(notification) => match notification.as_ref() {
                codex_app_server_protocol::ServerNotification::TurnStarted(notification)
                    if notification.turn.id == active_turn_id =>
                {
                    notification.turn.started_at
                }
                _ => None,
            },
            ThreadBufferedEvent::Request(_)
            | ThreadBufferedEvent::HistoryEntryResponse(_)
            | ThreadBufferedEvent::Mcp(_)
            | ThreadBufferedEvent::FeedbackSubmission(_)
            | ThreadBufferedEvent::InterruptFailure(_) => None,
        })
        .or_else(|| {
            store
                .turns
                .iter()
                .rev()
                .find(|turn| turn.id == active_turn_id)
                .and_then(|turn| turn.started_at)
        });
    started_at.and_then(elapsed_since_unix_seconds).or_else(|| {
        store
            .active_turn_timing()
            .map(|(_, started_at)| started_at.elapsed())
    })
}

fn elapsed_since_unix_seconds(started_at: i64) -> Option<Duration> {
    let started_at =
        UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(started_at).ok()?))?;
    SystemTime::now().duration_since(started_at).ok()
}

fn terminal_outcome(store: &ThreadEventStore) -> Option<AgentTerminalOutcome> {
    if store.active_turn_id().is_some() {
        return None;
    }
    let status = store
        .buffer
        .iter()
        .rev()
        .find_map(|event| match event {
            ThreadBufferedEvent::Notification(notification) => match notification.as_ref() {
                codex_app_server_protocol::ServerNotification::TurnCompleted(notification) => {
                    Some(&notification.turn.status)
                }
                _ => None,
            },
            ThreadBufferedEvent::Request(_)
            | ThreadBufferedEvent::HistoryEntryResponse(_)
            | ThreadBufferedEvent::Mcp(_)
            | ThreadBufferedEvent::FeedbackSubmission(_)
            | ThreadBufferedEvent::InterruptFailure(_) => None,
        })
        .or_else(|| store.turns.last().map(|turn| &turn.status))?;
    match status {
        TurnStatus::Completed => Some(AgentTerminalOutcome::Completed),
        TurnStatus::Interrupted => Some(AgentTerminalOutcome::Interrupted),
        TurnStatus::Failed => Some(AgentTerminalOutcome::Errored),
        TurnStatus::InProgress => None,
    }
}

pub(super) fn agent_fork_mode_label(fork_mode: UserAgentForkMode) -> String {
    match fork_mode {
        UserAgentForkMode::None => "none".to_string(),
        UserAgentForkMode::All => "all".to_string(),
        UserAgentForkMode::LastNTurns { turns } => format!("last {turns} turns"),
    }
}

fn thread_items_newest_first(store: &ThreadEventStore) -> impl Iterator<Item = &ThreadItemPayload> {
    store
        .buffer
        .iter()
        .rev()
        .filter_map(buffered_thread_item)
        .chain(
            store
                .turns
                .iter()
                .rev()
                .flat_map(|turn| turn.items.iter().rev().map(|item| &item.payload)),
        )
}

fn buffered_thread_item(event: &ThreadBufferedEvent) -> Option<&ThreadItemPayload> {
    match event {
        ThreadBufferedEvent::Notification(notification) => match notification.as_ref() {
            codex_app_server_protocol::ServerNotification::ItemStarted(notification) => {
                Some(&notification.item.payload)
            }
            codex_app_server_protocol::ServerNotification::ItemCompleted(notification) => {
                Some(&notification.item.payload)
            }
            _ => None,
        },
        ThreadBufferedEvent::Request(_)
        | ThreadBufferedEvent::HistoryEntryResponse(_)
        | ThreadBufferedEvent::Mcp(_)
        | ThreadBufferedEvent::FeedbackSubmission(_)
        | ThreadBufferedEvent::InterruptFailure(_) => None,
    }
}

fn user_input_preview(input: &[UserInput]) -> Option<String> {
    let display = ChatWidget::user_message_display_from_inputs(input);
    detailed_agent_preview(&display.message).or_else(|| {
        input.iter().find_map(|item| match item {
            UserInput::Image { .. } | UserInput::LocalImage { .. } => Some("[image]".to_string()),
            UserInput::Audio { .. } | UserInput::LocalAudio { .. } => Some("[audio]".to_string()),
            UserInput::Skill { name, .. } => Some(format!("[skill: {name}]")),
            UserInput::Mention { name, .. } => Some(format!("[mention: {name}]")),
            UserInput::Text { .. } => None,
        })
    })
}

#[cfg(test)]
#[path = "agent_control_summary_tests.rs"]
mod tests;

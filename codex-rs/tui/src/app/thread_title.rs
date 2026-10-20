//! Structured-output schema and normalization for generated TUI thread titles.
//!
//! Titles are generated on demand for an editable rename prompt and persisted only after
//! confirmation. Manual renames cancel pending requests; canceled events cannot affect
//! newer requests or another thread's prompt.

use super::App;
use super::thread_events::ThreadBufferedEvent;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::temporary_structured_request::TemporaryStructuredThreadOptions;
use crate::temporary_structured_request::TemporaryThreadKind;
use crate::temporary_structured_request::run_temporary_structured_turn;
use crate::temporary_structured_request::start_temporary_thread;
use crate::temporary_structured_request::unsubscribe_temporary_thread;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;
use codex_protocol::models::MessagePhase;
use codex_protocol::openai_models::ReasoningEffort;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) const THREAD_TITLE_MAX_CHARS: usize = 36;
const THREAD_TITLE_MODEL: &str = "gpt-5.6-luna";
/// Budget for the default prompt; custom instructions retain the same conversation budget.
pub(super) const THREAD_TITLE_PROMPT_MAX_BYTES: usize = 960;
const THREAD_TITLE_RECENT_MESSAGES: usize = 8;
const THREAD_TITLE_CONTEXT_PREFIX: &str = "\n\
Prioritize the current task and latest substantive user request.\n\n\
Recent conversation messages:\n";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GeneratedThreadTitle {
    title: String,
}

impl App {
    pub(super) fn finish_thread_title_generation(
        &mut self,
        thread_id: ThreadId,
        request_id: uuid::Uuid,
    ) {
        self.threads
            .pending_thread_titles
            .remove(&(thread_id, request_id));
    }

    /// A saved manual name supersedes any pending title generation for that thread.
    pub(super) fn cancel_thread_title_generation(&mut self, thread_id: ThreadId) {
        self.threads
            .pending_thread_titles
            .retain(|(id, _), cancellation| {
                if *id == thread_id {
                    cancellation.cancel();
                    false
                } else {
                    true
                }
            });
    }

    /// Generate a title without blocking the UI loop.
    pub(super) fn generate_thread_title(
        &mut self,
        app_server: &AppServerSession,
        thread_id: ThreadId,
        request_id: uuid::Uuid,
        prompt: String,
    ) {
        let request_handle = app_server.request_handle();
        if matches!(&request_handle, AppServerRequestHandle::Cloud(_)) {
            self.chat_widget
                .apply_thread_name_suggestion(thread_id, request_id, /*suggestion*/ None);
            return;
        }
        let std::collections::hash_map::Entry::Vacant(entry) = self
            .threads
            .pending_thread_titles
            .entry((thread_id, request_id))
        else {
            return;
        };
        let cancellation = entry.insert(CancellationToken::new()).clone();
        let model = if self.chat_widget.config_ref().model_provider_id == "openai"
            && self.chat_widget.has_chatgpt_account()
            && self
                .chat_widget
                .model_catalog()
                .try_list_models()
                .is_ok_and(|models| models.iter().any(|model| model.model == THREAD_TITLE_MODEL))
        {
            THREAD_TITLE_MODEL.to_string()
        } else {
            self.chat_widget.current_model().to_string()
        };
        let effort = (model == THREAD_TITLE_MODEL).then_some(ReasoningEffort::Low);
        let backend_id = app_server.backend_id();
        let event_sender = self.backend_completion_sender(backend_id);
        let config = self.chat_widget.config_ref();
        let options = TemporaryStructuredThreadOptions {
            kind: TemporaryThreadKind::Title,
            model,
            model_provider: config.model_provider_id.clone(),
            cwd: config.cwd.display().to_string(),
            active_permission_profile: config
                .permissions
                .active_permission_profile()
                .map(|profile| profile.id),
        };

        tokio::spawn(async move {
            let result = start_temporary_thread(&request_handle, options)
                .await
                .map(|thread| thread.thread.id)
                .map_err(|error| error.to_string());

            event_sender.send(AppEvent::ThreadTitleStarted {
                backend_id,
                origin: crate::app_event::OriginRequestHandle(request_handle),
                cancellation,
                thread_id,
                request_id,
                prompt,
                effort,
                result,
            });
        });
    }

    /// Register a started hidden thread and generate its structured title.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_thread_title_started(
        &mut self,
        app_server: &mut AppServerSession,
        request_handle: codex_app_server_client::AppServerRequestHandle,
        thread_id: ThreadId,
        request_id: uuid::Uuid,
        prompt: String,
        effort: Option<ReasoningEffort>,
        result: Result<String, String>,
        cancellation: CancellationToken,
    ) {
        let backend_id = app_server.backend_id();
        if cancellation.is_cancelled() {
            if let Ok(temporary_thread_id) = result {
                tokio::spawn(async move {
                    unsubscribe_temporary_thread(&request_handle, temporary_thread_id).await;
                });
            }
            return;
        }
        let temporary_thread_id = match result
            .and_then(|id| ThreadId::from_string(&id).map_err(|error| error.to_string()))
        {
            Ok(id) => id,
            Err(error) => {
                tracing::debug!(%error, "failed to start title-generation thread");
                self.finish_thread_title_generation(thread_id, request_id);
                if let Some(view) = self.thread_views.get_mut(backend_id.thread(thread_id)) {
                    view.chat_widget.apply_thread_name_suggestion(
                        thread_id, request_id, /*suggestion*/ None,
                    );
                }
                return;
            }
        };

        if !self
            .backend_registry
            .observe(backend_id, temporary_thread_id)
        {
            self.finish_thread_title_generation(thread_id, request_id);
            if let Some(view) = self.thread_views.get_mut(backend_id.thread(thread_id)) {
                view.chat_widget
                    .apply_thread_name_suggestion(thread_id, request_id, /*suggestion*/ None);
            }
            tokio::spawn(async move {
                unsubscribe_temporary_thread(&request_handle, temporary_thread_id.to_string())
                    .await;
            });
            return;
        }
        let (sender, receiver) = mpsc::unbounded_channel();
        self.threads
            .temporary_structured_requests
            .insert(temporary_thread_id, (TemporaryThreadKind::Title, sender));

        let event_sender = self.backend_completion_sender(backend_id);
        tokio::spawn(async move {
            let result = run_temporary_structured_turn(
                request_handle,
                TemporaryThreadKind::Title.turn_params(
                    temporary_thread_id.to_string(),
                    prompt,
                    thread_title_output_schema(),
                    effort,
                ),
                receiver,
                cancellation.clone(),
            )
            .await
            .map_err(|error| error.to_string());

            event_sender.send(AppEvent::GeneratedThreadTitle {
                backend_id,
                cancellation,
                thread_id,
                temporary_thread_id,
                request_id,
                result,
            });
        });
    }

    /// Suggest a title from stored and live conversation items without persisting it.
    pub(super) async fn suggest_thread_name(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        request_id: uuid::Uuid,
    ) {
        if self.chat_widget.thread_id() != Some(thread_id) {
            return;
        }

        let Some(channel) = self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .filter(|channel| {
                channel
                    .backend_id
                    .is_none_or(|owner| owner == app_server.backend_id())
            })
        else {
            self.chat_widget
                .apply_thread_name_suggestion(thread_id, request_id, /*suggestion*/ None);
            return;
        };

        let conversation = {
            let store = channel.store.lock().await;
            let mut seen = std::collections::HashSet::new();

            recent_conversation_messages(
                store
                    .turns
                    .iter()
                    .flat_map(Turn::item_payloads)
                    .chain(store.buffer.iter().filter_map(|event| {
                        let ThreadBufferedEvent::Notification(notification) = event else {
                            return None;
                        };

                        let ServerNotification::ItemCompleted(notification) = notification.as_ref()
                        else {
                            return None;
                        };

                        Some(&notification.item.payload)
                    }))
                    .filter(|item| seen.insert(item.id().to_string())),
            )
        };

        let Some(conversation) = conversation else {
            self.chat_widget
                .apply_thread_name_suggestion(thread_id, request_id, /*suggestion*/ None);
            return;
        };

        let instructions = self
            .local_settings
            .tui
            .rename_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
            .map_or_else(thread_title_instructions, str::to_string);
        self.generate_thread_title(
            app_server,
            thread_id,
            request_id,
            recent_conversation_thread_title_prompt(&conversation, &instructions),
        );
    }
}

/// Constrain generated metadata to one nonempty title within the display limit.
pub(super) fn thread_title_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "minLength": 1,
                "maxLength": THREAD_TITLE_MAX_CHARS,
            },
        },
        "required": ["title"],
        "additionalProperties": false,
    })
}

fn thread_title_instructions() -> String {
    format!(
        "Generate a concise, single-line task title of at most \
  {THREAD_TITLE_MAX_CHARS} characters and under five words where possible. \
  Start with an imperative verb. Capitalize only the first word unless the \
  user's language, proper nouns, acronyms, or code terms require otherwise. \
  Preserve ticket references exactly. Write in the user's language. \
  Do not use quotes, markdown, or trailing punctuation. \
  Do not answer the request."
    )
}

/// Format recent substantive messages chronologically without trusting their markup.
pub(super) fn recent_conversation_messages<'a, I>(items: I) -> Option<String>
where
    I: IntoIterator<Item = &'a ThreadItemPayload>,
    I::IntoIter: DoubleEndedIterator,
{
    let mut messages = items
        .into_iter()
        .rev()
        .filter_map(|item| match item {
            ThreadItemPayload::UserMessage { content, .. } => {
                let text = content
                    .iter()
                    .filter_map(|input| match input {
                        UserInput::Text { text, .. } => {
                            Some(crate::user_prompt::extract_prompt_request_with_offset(text).0)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                (!text.trim().is_empty()).then_some(("user", text))
            }
            ThreadItemPayload::AgentMessage {
                text,
                phase,
                inter_agent_source: None,
                attribution: None,
                ..
            } if !matches!(phase, Some(MessagePhase::Commentary)) && !text.trim().is_empty() => {
                Some(("assistant", text.clone()))
            }
            _ => None,
        })
        .take(THREAD_TITLE_RECENT_MESSAGES)
        .map(|(role, text)| {
            let escaped = text
                .trim()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");

            (role, escaped)
        })
        .collect::<Vec<_>>();

    if messages.is_empty() {
        return None;
    }

    messages.reverse();

    let conversation_bytes = THREAD_TITLE_PROMPT_MAX_BYTES.saturating_sub(
        recent_conversation_thread_title_prompt("", &thread_title_instructions()).len(),
    );
    let markup_bytes = "<conversation>\n".len()
        + "\n</conversation>".len()
        + messages.len().saturating_sub(/*rhs*/ 1)
        + messages
            .iter()
            .map(|(role, _)| "<message role=\"\"></message>".len() + role.len())
            .sum::<usize>();
    let message_bytes = conversation_bytes.saturating_sub(markup_bytes) / messages.len();
    let content_bytes = messages.iter().map(|(_, text)| text.len()).sum::<usize>();
    let should_truncate = content_bytes > conversation_bytes.saturating_sub(markup_bytes);
    let messages = messages
        .into_iter()
        .map(|(role, mut text)| {
            if should_truncate && text.len() > message_bytes {
                let mut end = message_bytes;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                if let Some(entity_start) = text[..end].rfind('&')
                    && !text[entity_start..end].contains(';')
                {
                    end = entity_start;
                }
                text.truncate(end);
            }

            format!("<message role=\"{role}\">{text}</message>")
        })
        .collect::<Vec<_>>();

    Some(format!(
        "<conversation>\n{}\n</conversation>",
        messages.join("\n")
    ))
}

/// Bound conversation data while preserving complete Unicode and configured instructions.
///
/// Keep the default conversation budget even when custom instructions change length, so
/// a long naming preference cannot cut off the selected messages or their markup.
pub(super) fn recent_conversation_thread_title_prompt(
    conversation: &str,
    instructions: &str,
) -> String {
    let prefix = format!("{instructions}{THREAD_TITLE_CONTEXT_PREFIX}");
    let conversation = conversation.trim();
    let remaining_bytes = THREAD_TITLE_PROMPT_MAX_BYTES
        .saturating_sub(thread_title_instructions().len() + THREAD_TITLE_CONTEXT_PREFIX.len());
    let mut start = conversation.len().saturating_sub(remaining_bytes);
    while !conversation.is_char_boundary(start) {
        start += 1;
    }
    let conversation = &conversation[start..];

    format!("{prefix}{conversation}")
}

/// Normalize a generated title and truncate it without splitting Unicode characters.
pub(super) fn parse_thread_title(response: &str) -> Option<String> {
    if !response.trim_start().starts_with('{') {
        return None;
    }

    let title = serde_json::from_str::<GeneratedThreadTitle>(response)
        .ok()?
        .title;

    let normalized = title
        .trim()
        .trim_matches(|character| matches!(character, '"' | '\'' | '`' | '“' | '”' | '‘' | '’'))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', '?', '!'])
        .trim_end()
        .to_string();

    if normalized.is_empty() {
        return None;
    }

    Some(normalized.chars().take(THREAD_TITLE_MAX_CHARS).collect())
}

#[cfg(test)]
#[path = "thread_title_tests.rs"]
mod tests;

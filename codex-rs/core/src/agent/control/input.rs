//! Trusted presentation provenance is carried separately from model-visible input.

use super::*;
use codex_protocol::protocol::AgentInputPresentation;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::user_input::UserInput;

/// Model dispatch retains the exact runtime chosen during target resolution.
#[derive(Clone, Copy)]
pub(crate) enum AgentInputTarget {
    Current(ThreadId),
    Exact(SessionPresentationId),
}

impl AgentInputTarget {
    pub(super) fn thread_id(self) -> ThreadId {
        match self {
            Self::Current(thread_id) => thread_id,
            Self::Exact(presentation) => presentation.thread_id,
        }
    }

    pub(super) fn validate(self, thread: &CodexThread) -> CodexResult<()> {
        if let Self::Exact(presentation) = self
            && thread.session.presentation_id() != presentation
        {
            return Err(CodexErr::ThreadNotFound(presentation.thread_id));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) enum AgentControlInput {
    User(Vec<UserInput>),
    ResolvedUser {
        content: Vec<ResolvedUserInput>,
        presentation: Vec<UserInput>,
    },
    PreparedAgentInput(Box<codex_protocol::PreparedAgentInput>),
    AttributedAgentInput {
        content: Vec<ResolvedUserInput>,
        attribution: Box<codex_protocol::AgentInputAttribution>,
        presentation: Vec<UserInput>,
    },
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;

impl AgentControlInput {
    pub(super) fn resolved_user(content: Vec<ResolvedUserInput>) -> Self {
        let presentation = content
            .iter()
            .map(ResolvedUserInput::to_user_input)
            .collect();
        Self::ResolvedUser {
            content,
            presentation,
        }
    }

    pub(crate) fn presentation(&self) -> &[UserInput] {
        match self {
            Self::User(input) => input,
            Self::ResolvedUser { presentation, .. }
            | Self::AttributedAgentInput { presentation, .. } => presentation,
            Self::PreparedAgentInput(_) => &[],
        }
    }

    pub(crate) fn preview(&self) -> String {
        match self {
            Self::PreparedAgentInput(input) => {
                input.readable_content().unwrap_or_default().to_owned()
            }
            Self::User(_) | Self::ResolvedUser { .. } | Self::AttributedAgentInput { .. } => {
                render_client_input_preview(self.presentation())
            }
        }
    }

    pub(super) async fn into_request(self) -> CodexResult<TurnInputRequest<ResolvedUserInput>> {
        use crate::codex_thread::resolve_client_inputs;
        match self {
            Self::User(content) => Ok(TurnInputRequest::user_input(
                resolve_client_inputs(content).await?,
            )),
            Self::ResolvedUser { content, .. } => Ok(TurnInputRequest::user_input(content)),
            Self::PreparedAgentInput(input) => {
                Ok(TurnInputRequest::new(TurnInput::PreparedAgentInput(input)))
            }
            Self::AttributedAgentInput {
                content,
                attribution,
                presentation,
            } => Ok(TurnInputRequest::new(TurnInput::AgentInput {
                content,
                presentation: AgentInputPresentation::AttributedInput {
                    attribution,
                    input: presentation,
                },
                context: Vec::new(),
            })),
        }
    }
}

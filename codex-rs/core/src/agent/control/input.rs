//! Trusted presentation provenance is carried separately from model-visible input.

use super::*;
use codex_protocol::protocol::AgentInputPresentation;
use codex_protocol::turn_input::TurnInput;

#[derive(Clone)]
pub(crate) enum AgentControlInput {
    User(Vec<UserInput>),
    AttributedAgent {
        content: Vec<UserInput>,
        transcript: String,
        presentation: Vec<UserInput>,
    },
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;

impl AgentControlInput {
    pub(crate) fn presentation(&self) -> &[UserInput] {
        match self {
            Self::User(input) => input,
            Self::AttributedAgent { presentation, .. } => presentation,
        }
    }

    pub(super) async fn into_request(self) -> CodexResult<TurnInputRequest<ResolvedUserInput>> {
        use crate::codex_thread::resolve_client_inputs;
        match self {
            Self::User(content) => Ok(TurnInputRequest::user_input(
                resolve_client_inputs(content).await?,
            )),
            Self::AttributedAgent {
                content,
                transcript,
                ..
            } => Ok(TurnInputRequest::new(TurnInput::AgentInput {
                content: resolve_client_inputs(content).await?,
                presentation: AgentInputPresentation::Attributed(transcript),
            })),
        }
    }
}

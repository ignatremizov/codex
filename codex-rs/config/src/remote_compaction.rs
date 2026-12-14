use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// Controls the history included in display-summary input and retained-history reconciliation
/// input. All categories are included by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct RemoteCompactionHandoffInput {
    /// Include checkpoints from previous compactions.
    pub prior_checkpoints: bool,
    /// Include messages exchanged with other agents.
    pub agent_messages: bool,
    /// Include developer instructions.
    pub developer_instructions: bool,
    /// Include tool results.
    pub tool_results: bool,
    /// Include media in messages and tool results.
    pub media: bool,
}

impl Default for RemoteCompactionHandoffInput {
    fn default() -> Self {
        Self {
            prior_checkpoints: true,
            agent_messages: true,
            developer_instructions: true,
            tool_results: true,
            media: true,
        }
    }
}

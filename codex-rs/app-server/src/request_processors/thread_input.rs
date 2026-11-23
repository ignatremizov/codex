use super::invalid_request;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_core::CodexThread;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

pub(super) const DIRECT_INPUT_TO_V3_SUBAGENT_ERROR: &str =
    "direct app-server input is not allowed for multi-agent v3 sub-agents";

/// Mirrors the ownership policy in request validation and thread capability responses.
pub(super) fn can_accept_direct_input(
    multi_agent_version: Option<MultiAgentVersion>,
    session_source: &SessionSource,
) -> bool {
    session_source.allows_direct_user_input(multi_agent_version)
}

/// Native spawned workers have a separate, narrowly typed history-injection path.
pub(super) fn is_runtime_spawned_child(
    multi_agent_version: Option<MultiAgentVersion>,
    session_source: &SessionSource,
) -> bool {
    multi_agent_version.is_some_and(MultiAgentVersion::uses_v2_runtime)
        && matches!(
            session_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        )
}

pub(super) async fn ensure_direct_input_allowed(
    thread: &CodexThread,
) -> Result<(), JSONRPCErrorError> {
    if !thread.allows_direct_user_input().await {
        return Err(invalid_request(DIRECT_INPUT_TO_V3_SUBAGENT_ERROR));
    }

    Ok(())
}

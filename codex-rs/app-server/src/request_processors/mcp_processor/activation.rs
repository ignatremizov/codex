//! Thread-scoped admission for explicit MCP inventory in model context.

use super::McpRequestProcessor;
use super::ensure_direct_input_allowed;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use codex_app_server_protocol::ClientResponsePayload;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::ThreadMcpServerActivateOutcome;
use codex_app_server_protocol::ThreadMcpServerActivateParams;
use codex_app_server_protocol::ThreadMcpServerActivateResponse;
use codex_protocol::protocol::Op;

impl McpRequestProcessor {
    pub(crate) async fn thread_mcp_server_activate(
        &self,
        params: ThreadMcpServerActivateParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let ThreadMcpServerActivateParams {
            thread_id,
            server_name,
        } = params;
        let (_, thread) = self.load_thread(&thread_id).await?;
        ensure_direct_input_allowed(thread.as_ref()).await?;
        Box::pin(crate::mcp_refresh::reload_thread_mcp_config(
            &thread,
            &self.config_manager,
        ))
        .await
        .map_err(|error| {
            internal_error(format!(
                "failed to refresh MCP configuration for thread {thread_id}: {error:#}"
            ))
        })?;
        let (mcp_config, _) = thread.current_mcp_config_and_runtime_context().await;
        let Some(registration) = mcp_config.mcp_server_catalog.server_by_name(&server_name) else {
            return Err(invalid_request(format!(
                "unknown MCP server `{server_name}` for thread {thread_id}"
            )));
        };
        if !registration.config().enabled {
            return Err(invalid_request(format!(
                "MCP server `{server_name}` is disabled for thread {thread_id}"
            )));
        }

        let outcome = if thread
            .mcp_server_would_be_direct_at_session_start(&server_name)
            .await
        {
            ThreadMcpServerActivateOutcome::AlreadyImplicitlyAvailable
        } else if thread.mcp_server_use_context_is_current(&server_name).await {
            ThreadMcpServerActivateOutcome::AlreadyActivated
        } else {
            thread
                .submit(Op::ActivateMcpServer {
                    server_name: server_name.clone(),
                })
                .await
                .map_err(|err| {
                    internal_error(format!(
                        "failed to queue MCP server `{server_name}` activation: {err}"
                    ))
                })?;
            // Submission is admission, not proof that the actor has captured or persisted tools.
            ThreadMcpServerActivateOutcome::Activated
        };
        Ok(Some(ThreadMcpServerActivateResponse { outcome }.into()))
    }
}

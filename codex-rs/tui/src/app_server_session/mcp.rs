//! Explicit MCP activation is request admission, not a new sampling turn.

use super::*;
use codex_app_server_protocol::ServerReadParams;
use codex_app_server_protocol::ServerReadResponse;
use codex_app_server_protocol::ThreadMcpServerActivateOutcome;
use codex_app_server_protocol::ThreadMcpServerActivateParams;
use codex_app_server_protocol::ThreadMcpServerActivateResponse;

impl AppServerSession {
    pub(crate) async fn thread_mcp_server_activate(
        &mut self,
        thread_id: ThreadId,
        server_name: String,
        environment_id: Option<String>,
    ) -> Result<ThreadMcpServerActivateOutcome> {
        if environment_id.is_some() {
            let request_id = self.next_request_id();
            let server: ServerReadResponse = tokio::time::timeout(
                std::time::Duration::from_secs(/*secs*/ 10),
                self.request_handle()
                    .request_typed(ClientRequest::ServerRead {
                        request_id,
                        params: ServerReadParams {},
                    }),
            )
            .await
            .wrap_err("MCP activation capability check timed out")??;
            color_eyre::eyre::ensure!(
                server.supports_environment_mcp_activation,
                "this server does not support selecting an MCP environment; upgrade the server and retry"
            );
        }
        let request_id = self.next_request_id();
        let response: ThreadMcpServerActivateResponse = self
            .request_handle()
            .request_typed(ClientRequest::ThreadMcpServerActivate {
                request_id,
                params: ThreadMcpServerActivateParams {
                    thread_id: thread_id.to_string(),
                    server_name,
                    environment_id,
                },
            })
            .await
            .wrap_err("thread/mcpServer/activate failed")?;
        Ok(response.outcome)
    }
}

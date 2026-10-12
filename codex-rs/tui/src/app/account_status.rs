//! Refreshes identity details omitted by account-update notifications without blocking terminal input.
//! Results carry a request ID so account changes and reconnects reject obsolete identities.

use super::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use codex_app_server_protocol::Account;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::GetAccountParams;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::RequestId;
use std::time::Duration;
use uuid::Uuid;

impl App {
    pub(super) fn refresh_account_email(&mut self, app_server: &AppServerSession) {
        self.account_email_request_id = None;
        if !self.chat_widget.has_chatgpt_account() {
            return;
        }
        let request_id = Uuid::new_v4();
        self.account_email_request_id = Some(request_id);
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(
                Duration::from_secs(/*secs*/ 10),
                request_handle.request_typed::<GetAccountResponse>(ClientRequest::GetAccount {
                    request_id: RequestId::String(format!("account-status-{request_id}")),
                    params: GetAccountParams {
                        refresh_token: false,
                    },
                }),
            )
            .await;
            let (email, workspace, plan_type) = match result {
                Ok(Ok(response)) => match response.account {
                    Some(Account::Chatgpt {
                        email,
                        workspace_name,
                        plan_type,
                    }) => (
                        email,
                        crate::app_server_session::workspace_display(
                            workspace_name,
                            response.workspace_routing,
                        ),
                        Some(plan_type),
                    ),
                    Some(Account::ApiKey {} | Account::AmazonBedrock { .. } | Account::Gcp {})
                    | None => (None, None, None),
                },
                Ok(Err(_)) | Err(_) => {
                    tracing::warn!("failed to read account identity after account update");
                    (None, None, None)
                }
            };
            app_event_tx.send(AppEvent::AccountEmailLoaded {
                request_id,
                email,
                workspace,
                plan_type,
            });
        });
    }
}

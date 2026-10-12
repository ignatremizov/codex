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

pub(super) struct AccountEmailRequestId {
    pub(super) id: Uuid,
    pub(super) backend_id: crate::backend_id::BackendId,
    pub(super) provider_id: String,
    pub(super) provider: Option<codex_model_provider_info::ModelProviderInfo>,
    pub(super) uses_openai_auth: bool,
}

impl App {
    pub(super) fn refresh_account_email(&mut self, app_server: &AppServerSession) {
        self.account_email_request_id = None;
        if !self.chat_widget.has_chatgpt_account() {
            return;
        }
        let request_id = Uuid::new_v4();
        let source = &self.chat_widget;
        let provider_id = source.quota_provider_id();
        let provider = source.config_ref().model_providers.get(provider_id);
        self.account_email_request_id = Some(Box::new(AccountEmailRequestId {
            id: request_id,
            backend_id: app_server.backend_id(),
            provider_id: provider_id.into(),
            provider: provider.cloned(),
            uses_openai_auth: source.requires_openai_auth
                && provider.is_some_and(|p| p.requires_openai_auth),
        }));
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

use std::path::Path;

use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadSortKey;
use codex_core::read_session_meta_line;

use super::all_thread_source_kinds;
use super::cwds_match;
use super::latest_thread_cwd;

/// Pick a saved thread for `exec resume --last` on the connection that will admit input.
pub async fn resolve_last_resume_thread_id(
    client: &AppServerRequestHandle,
    request_id: RequestId,
    model_provider_id: &str,
    cwd: Option<&Path>,
    mut use_state_db_only: bool,
) -> anyhow::Result<Option<String>> {
    let mut cursor = None;
    loop {
        let response: ThreadListResponse = client
            .request_typed(ClientRequest::ThreadList {
                request_id: request_id.clone(),
                params: ThreadListParams {
                    include_attached_threads: false,
                    current_account_only: true,
                    included_thread_ids: None,
                    excluded_thread_ids: None,
                    attached_to_thread_id: None,
                    originators: None,
                    cursor,
                    limit: Some(100),
                    sort_key: Some(ThreadSortKey::UpdatedAt),
                    sort_direction: None,
                    model_providers: Some(vec![model_provider_id.to_string()]),
                    source_kinds: Some(all_thread_source_kinds()),
                    archived: Some(false),
                    section_id: None,
                    project_id: None,
                    parent_thread_id: None,
                    ancestor_thread_id: None,
                    cwd: None,
                    use_state_db_only,
                    search_term: None,
                },
            })
            .await
            .map_err(|err| anyhow::anyhow!("thread/list: {err}"))?;
        for thread in response.data {
            if use_state_db_only && let Some(path) = thread.path.as_deref() {
                let Ok(session_meta) = read_session_meta_line(path).await else {
                    continue;
                };
                if session_meta.meta.id.to_string() != thread.id {
                    continue;
                }
            }
            if let Some(cwd) = cwd
                && !cwds_match(cwd, latest_thread_cwd(&thread).await.as_path())
            {
                continue;
            }
            // A usable SQLite candidate is authoritative. Scan only after a complete miss.
            return Ok(Some(thread.id));
        }
        let Some(next_cursor) = response.next_cursor else {
            if use_state_db_only {
                use_state_db_only = false;
                cursor = None;
                continue;
            }
            return Ok(None);
        };
        cursor = Some(next_cursor);
    }
}

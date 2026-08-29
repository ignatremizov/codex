//! `thread/delete` request handling.

use super::thread_processor::unsupported_thread_store_operation;
use super::*;
use codex_protocol::protocol::ThreadSource;

impl ThreadRequestProcessor {
    pub(crate) async fn thread_delete(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadDeleteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let result = {
            let _thread_list_state_permit = self.acquire_thread_list_state_permit().await?;
            self.thread_delete_response(params).await
        };
        match result {
            Ok((response, deleted_thread_ids)) => {
                self.outgoing
                    .send_response(request_id.clone(), response)
                    .await;
                for deleted_thread_id in deleted_thread_ids {
                    self.send_thread_deleted_notification(deleted_thread_id.to_string())
                        .await;
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn thread_delete_response(
        &self,
        params: ThreadDeleteParams,
    ) -> Result<(ThreadDeleteResponse, Vec<ThreadId>), JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        self.validate_thread_delete(thread_id).await?;
        let mut thread_ids = vec![thread_id];
        let local_store = self
            .thread_store
            .as_any()
            .downcast_ref::<LocalThreadStore>();
        for child in params.saved_side_chat_ids.into_iter().flatten() {
            if local_store.is_none() {
                return Err(invalid_request(
                    "saved side chat deletion requires a local thread store",
                ));
            }
            let child = ThreadId::from_string(&child)
                .map_err(|err| invalid_request(format!("invalid saved side chat id: {err}")))?;
            let saved = self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id: child,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(thread_store_delete_error)?;
            if saved.attached_to_thread_id != Some(thread_id)
                || saved.forked_from_id != Some(thread_id)
                || !matches!(
                    saved.thread_source.as_ref(),
                    Some(ThreadSource::Feature(source)) if source == ThreadSource::TUI_SIDE_CHAT
                )
            {
                return Err(invalid_request(format!(
                    "Thread {child} is an attachment outside the TUI sidebar for {thread_id}. Remove it before deleting the conversation."
                )));
            }
            if !thread_ids.contains(&child) {
                thread_ids.push(child);
            }
        }
        if let Some(store) = local_store {
            store
                .preflight_delete_threads(&thread_ids, /*include_fork_references*/ true)
                .await
                .map_err(thread_store_delete_error)?;
        }
        for id in &thread_ids {
            self.prepare_thread_for_delete(*id).await?;
        }

        if let Some(store) = local_store
            && thread_ids.len() > 1
        {
            // Side chats were individually selected and validated above. Their own
            // agent descendants are outside the delete set.
            thread_ids.reverse();
            store
                .delete_threads_preserving_agent_graph(&thread_ids)
                .await
                .map_err(thread_store_delete_error)?;
            return Ok((ThreadDeleteResponse {}, thread_ids));
        }

        let rollout_delete = self
            .thread_store
            .delete_thread(StoreDeleteThreadParams { thread_id })
            .await;
        match rollout_delete {
            Ok(()) | Err(ThreadStoreError::ThreadNotFound { .. }) => {}
            Err(err) => return Err(thread_store_delete_error(err)),
        }

        Ok((ThreadDeleteResponse {}, thread_ids))
    }

    async fn send_thread_deleted_notification(&self, thread_id: String) {
        self.outgoing
            .send_server_notification(ServerNotification::ThreadDeleted(
                ThreadDeletedNotification { thread_id },
            ))
            .await;
    }

    async fn validate_thread_delete(&self, thread_id: ThreadId) -> Result<(), JSONRPCErrorError> {
        if let Ok(thread) = self.thread_manager.get_thread(thread_id).await {
            if !thread.config_snapshot().await.ephemeral {
                return Ok(());
            }
            return Err(invalid_request(format!(
                "thread is not persisted and cannot be deleted: {thread_id}"
            )));
        }
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(ThreadStoreError::ThreadNotFound { .. }) => {
                let Some(state_db) = self.state_db.as_ref() else {
                    return Err(thread_store_delete_error(
                        ThreadStoreError::ThreadNotFound { thread_id },
                    ));
                };
                if state_db
                    .get_thread(thread_id)
                    .await
                    .map_err(|err| {
                        internal_error(format!(
                            "failed to read app-server state for {thread_id}: {err}"
                        ))
                    })?
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(thread_store_delete_error(
                        ThreadStoreError::ThreadNotFound { thread_id },
                    ))
                }
            }
            Err(err) => Err(thread_store_delete_error(err)),
        }
    }

    async fn prepare_thread_for_delete(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        self.prepare_thread_for_removal(thread_id, "delete").await?;
        if let Some(log_db) = self.log_db.as_ref() {
            log_db.flush().await;
        }
        Ok(())
    }
}

fn thread_store_delete_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => {
            invalid_request(format!("thread not found: {thread_id}"))
        }
        ThreadStoreError::InvalidRequest { message } | ThreadStoreError::Conflict { message } => {
            invalid_request(message)
        }
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!("failed to delete thread: {err}")),
    }
}

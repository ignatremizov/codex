use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_rollout::RolloutConfig;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutRecorder;
use codex_rollout::RolloutRecorderParams;

use super::LocalThreadStore;
use super::paginated_fork;
use super::thread_rollout_resolver;
use crate::ForkBoundary;
use crate::RevertThreadParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

/// Revert an unloaded paginated thread by creating a new immutable rollout file.
///
/// Old rollouts stay intact. The new file references the retained prefix, and the only mutable
/// cutover is the existing SQLite rollout-path pointer for the thread.
pub(super) async fn revert(
    store: &LocalThreadStore,
    params: RevertThreadParams,
) -> ThreadStoreResult<()> {
    let RevertThreadParams {
        thread_id,
        before_turn_id,
        before_item_id,
        multi_agent_version,
    } = params;
    let state_db = store
        .state_db()
        .await
        .ok_or(ThreadStoreError::Unsupported {
            operation: "revert_thread",
        })?;
    let _lifecycle_guard = store.live_writer_locks.lock_lifecycle(thread_id).await;
    let _live_writer_guard = store.live_writer_locks.lock(thread_id).await;
    store.ensure_live_recorder_absent(thread_id).await?;
    let writer_lock = store.acquire_writer_lock(thread_id)?;

    // Resolution may return a compressed sibling. Keep SQLite's exact stored path for the CAS.
    let stored_metadata = state_db
        .get_thread(thread_id)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to read thread metadata for {thread_id}: {err}"),
        })?
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    let expected_sqlite_path = stored_metadata.rollout_path;
    let current_rollout = thread_rollout_resolver::resolve_current(store, thread_id)
        .await?
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    let source_path = current_rollout.path;
    let source_meta_line = codex_rollout::read_session_meta_line(source_path.as_path())
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "failed to read current paginated rollout {}: {err}",
                source_path.display()
            ),
        })?;
    let mut source_meta = source_meta_line.meta.clone();
    if source_meta.id != current_rollout.thread_id {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("current rollout for {thread_id} belongs to another thread"),
        });
    }
    if source_meta.history_mode != ThreadHistoryMode::Paginated {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("thread {thread_id} does not use paginated history"),
        });
    }

    // Older binaries can omit creator fields when replacing a rollout during revert.
    source_meta.creator_user_id = source_meta
        .creator_user_id
        .or(stored_metadata.creator_user_id);
    source_meta.creator_account_id = source_meta
        .creator_account_id
        .or(stored_metadata.creator_account_id);

    // Preserve old-reader compatibility when introducing the first reference to a standalone
    // source. Already-shared ancestors stay read-only; their offsets address decoded JSONL bytes.
    let lineage = store
        .resolve_rollout_lineage(thread_id, /*initial_path*/ None)
        .await?;
    let boundary = &match before_item_id {
        Some(item_id) => ForkBoundary::BeforeItem {
            turn_id: before_turn_id.clone(),
            item_id,
        },
        None => ForkBoundary::BeforeTurn(before_turn_id.clone()),
    };
    let standalone_rollout_id = source_meta
        .history_base
        .is_none()
        .then_some(current_rollout.rollout_id);
    let (history_base, interrupted_turn, selected_catalog) = lineage
        .read_with_fallback(store, |mut lineage| {
            let source_meta_line = source_meta_line.clone();
            let before_turn_id = &before_turn_id;
            async move {
                for segment in &mut lineage.segments {
                    if Some(segment.rollout_id()) == standalone_rollout_id {
                        segment.rollout_path = codex_rollout::materialize_rollout_for_reference(
                            segment.rollout_path.as_path(),
                        )
                        .await
                        .map_err(|err| ThreadStoreError::Internal {
                            message: format!(
                                "failed to materialize rollout {} for revert: {err}",
                                segment.rollout_path.display()
                            ),
                        })?;
                    }
                    super::thread_history_materialization::materialize_to_sqlite_with_reads(
                        store,
                        segment.rollout_id(),
                        segment.rollout_path.as_path(),
                        &lineage.reads,
                    )
                    .await?;
                }
                let interrupted_turn = if matches!(boundary, ForkBoundary::BeforeItem { .. }) {
                    let turn = super::thread_history::find_source_turn(
                        store.thread_history_db().await?,
                        &lineage,
                        before_turn_id,
                    )
                    .await?;
                    Some(RolloutItem::EventMsg(EventMsg::TurnAborted(
                        TurnAbortedEvent {
                            root_turn_id: turn.root_turn_id,
                            turn_id: Some(before_turn_id.clone()),
                            client_turn_id: turn.client_turn_id,
                            reason: TurnAbortReason::Interrupted,
                            error: None,
                            started_at: turn.started_at,
                            completed_at: None,
                            duration_ms: None,
                        },
                    )))
                } else {
                    None
                };
                let history_base =
                    paginated_fork::history_base_at_boundary(store, thread_id, boundary, &lineage)
                        .await?;
                // Keep the current catalog under the same selected frozen-lineage guards.
                // Neither reverting a prompt nor fallback to another ancestor is a tool rollback.
                let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
                let selected_catalog = tokio::task::spawn_blocking(move || {
                    let items = super::model_context::rollback::load_full_lineage(
                        &lineage,
                        source_meta_line,
                        || stop.is_closed(),
                    )?;
                    Ok::<_, std::io::Error>(
                        codex_history::latest_dynamic_tools(&items).map(<[_]>::to_vec),
                    )
                })
                .await
                .map_err(|error| ThreadStoreError::Internal {
                    message: format!("failed to join revert catalog scan: {error}"),
                })?;
                drop(keep_running);
                Ok((
                    history_base,
                    interrupted_turn,
                    selected_catalog.map_err(thread_store_io_error)?,
                ))
            }
        })
        .await?;
    source_meta.dynamic_tools = selected_catalog.clone();

    let forked_from_ordinal_exclusive =
        codex_rollout::forked_from_ordinal_exclusive(&source_meta, Some(source_path.as_path()))
            .map(|cutoff| {
                // Reverting into inherited history can shrink, but never grow, the parent prefix.
                cutoff.min(history_base.map_or(0, |base| base.end_ordinal_exclusive))
            });

    source_meta.multi_agent_version = multi_agent_version.or(source_meta.multi_agent_version);
    let rollout_id = ThreadId::new();
    super::mailbox_recovery::reconcile_before_revert(store, thread_id, source_path.as_path())
        .await?;
    let recorder = create_replacement_recorder(
        store,
        source_meta,
        rollout_id,
        history_base,
        forked_from_ordinal_exclusive,
        writer_lock,
    )
    .await?;
    let replacement_path = recorder.rollout_path().to_path_buf();
    if let Some(interrupted_turn) = interrupted_turn {
        recorder
            .record_canonical_items(&[interrupted_turn])
            .await
            .map_err(thread_store_io_error)?;
    }
    if let Some(tools) = selected_catalog {
        // A retained older update would override the new header. Persist a local suffix
        // update as well, including an explicit clear, before publishing the replacement.
        recorder
            .record_canonical_items(&[RolloutItem::DynamicToolsUpdated { thread_id, tools }])
            .await
            .map_err(thread_store_io_error)?;
    }
    recorder.persist().await.map_err(thread_store_io_error)?;
    recorder.shutdown().await.map_err(thread_store_io_error)?;

    let replaced = state_db
        .replace_rollout_path_if_current(
            thread_id,
            expected_sqlite_path.as_path(),
            replacement_path.as_path(),
        )
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to switch thread {thread_id} to reverted rollout: {err}"),
        })?;
    if !replaced {
        let _ = tokio::fs::remove_file(replacement_path.as_path()).await;
        return Err(ThreadStoreError::Conflict {
            message: format!("thread {thread_id} changed while it was being reverted"),
        });
    }
    Ok(())
}

async fn create_replacement_recorder(
    store: &LocalThreadStore,
    source_meta: codex_rollout::SessionMeta,
    rollout_id: ThreadId,
    history_base: Option<codex_protocol::protocol::HistoryPosition>,
    forked_from_ordinal_exclusive: Option<u64>,
    writer_lock: super::WriterLockGuard,
) -> ThreadStoreResult<RolloutRecorder> {
    let config = RolloutConfig {
        codex_home: store.config.codex_home.clone(),
        sqlite: store.config.sqlite.clone(),
        cwd: source_meta.cwd.clone(),
        model_provider_id: source_meta
            .model_provider
            .clone()
            .unwrap_or_else(|| store.config.default_model_provider_id.clone()),
        generate_memories: source_meta.memory_mode.as_deref() != Some("disabled"),
    };
    let mut params = RolloutRecorderParams::new(
        source_meta.id,
        source_meta.forked_from_id,
        source_meta.parent_thread_id,
        source_meta.source,
        source_meta.thread_source,
        source_meta.originator,
        source_meta.base_instructions.unwrap_or_default(),
        source_meta.dynamic_tools.unwrap_or_default(),
    )
    .with_creator(
        source_meta.creator_user_id,
        source_meta.creator_account_id,
        source_meta.account_scoped,
    )
    .with_session_id(source_meta.session_id)
    .with_attached_thread(source_meta.attached_thread)
    .with_rollout_id(rollout_id)
    .with_selected_capability_roots(source_meta.selected_capability_roots)
    .with_runtime_workspace_roots(source_meta.runtime_workspace_roots)
    .with_multi_agent_version(source_meta.multi_agent_version)
    .with_history_mode(ThreadHistoryMode::Paginated)
    .with_history_base(history_base)
    .with_forked_from_ordinal_exclusive(forked_from_ordinal_exclusive)
    .with_subagent_history_start_ordinal(source_meta.subagent_history_start_ordinal);
    if let Some(context_window) = source_meta.context_window {
        params = params.with_initial_window_id(context_window.window_id);
    }
    RolloutRecorder::new_with_writer_lock(&config, params, writer_lock)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to create reverted rollout: {err}"),
        })
}

fn thread_store_io_error(err: std::io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: err.to_string(),
    }
}

#[cfg(test)]
#[path = "revert_thread_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "revert_mailbox_tests.rs"]
mod mailbox_tests;

#[cfg(test)]
#[path = "revert_inventory_tests.rs"]
mod inventory_tests;

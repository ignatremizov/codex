//! Keeps the exact lineage used by a paginated read fresh in the derived database.
//!
//! Reservations use the existing process-local lifecycle contract; they are not cross-process
//! writer ownership. Never acquire lifecycle reservations while holding a writer mutex.

use codex_protocol::ThreadId;
use codex_protocol::protocol::ThreadHistoryMode;
use tokio::sync::OwnedRwLockReadGuard;

use super::super::LocalThreadStore;
use super::super::live_writer::live_writer_parts;
use super::super::rollout_lineage::LineageWalk;
use super::super::rollout_lineage::RolloutLineage;
use super::super::thread_history_materialization;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) struct PreparedHistoryRead {
    pub(super) lineage: RolloutLineage,
    _reservations: Vec<OwnedRwLockReadGuard<()>>,
}

pub(super) async fn prepare_lazy<'a>(
    store: &'a LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    operation: &'static str,
) -> ThreadStoreResult<LineageWalk<'a>> {
    let reservation = store.live_writer_locks.reserve_lifecycle(thread_id).await;
    if !check_metadata(store, thread_id, include_archived, operation).await? {
        // A live paginated recorder can flush its canonical header before publishing
        // its index row. Recheck under the writer lock before accepting that source.
        let _writer = store.live_writer_locks.lock(thread_id).await;
        if !check_metadata(store, thread_id, include_archived, operation).await?
            && !matches!(
                live_writer_parts(store, thread_id).await,
                Ok((recorder, _, ThreadHistoryMode::Paginated)) if recorder.has_flushed_creation_meta()
            )
        {
            return Err(ThreadStoreError::Unsupported { operation });
        }
    }
    Ok(LineageWalk::for_history_page(store, thread_id).with_history_page_reservation(reservation))
}

pub(super) async fn prepare(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    operation: &'static str,
) -> ThreadStoreResult<PreparedHistoryRead> {
    for _ in 0..3 {
        validate_metadata(store, thread_id, include_archived, operation).await?;
        let discovered = store
            .resolve_rollout_lineage_for_history_page(thread_id)
            .await?;
        let prepared = discovered
            .read_with_fallback(store, |lineage| async move {
                let thread_ids = stable_thread_ids(&lineage, thread_id);
                let mut reservations = Vec::with_capacity(thread_ids.len());
                // Match batch lifecycle operations' ordering and use one reservation per
                // stable thread. Each alternate may have a different ancestry.
                for id in thread_ids {
                    reservations.push(store.live_writer_locks.reserve_lifecycle(id).await);
                }
                validate_metadata(store, thread_id, include_archived, operation).await?;
                if !lineage.is_current_history_page(store).await? {
                    return Ok(None);
                }
                for segment in lineage.segments() {
                    let _writer = store.live_writer_locks.lock(segment.thread_id).await;
                    thread_history_materialization::refresh_page_projection(
                        store,
                        segment.rollout_id(),
                        &segment.rollout_path,
                        &lineage.reads,
                    )
                    .await?;
                }
                Ok(Some(PreparedHistoryRead {
                    lineage,
                    _reservations: reservations,
                }))
            })
            .await?;
        if let Some(prepared) = prepared {
            return Ok(prepared);
        }
    }
    Err(ThreadStoreError::Conflict {
        message: format!("thread {thread_id} lineage changed while preparing its history read"),
    })
}

fn stable_thread_ids(lineage: &RolloutLineage, requested_thread_id: ThreadId) -> Vec<ThreadId> {
    let mut ids = vec![requested_thread_id];
    for segment in lineage.segments() {
        ids.push(segment.thread_id);
    }
    ids.sort_unstable_by_key(ToString::to_string);
    ids.dedup();
    ids
}

pub(super) async fn validate_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    operation: &'static str,
) -> ThreadStoreResult<()> {
    if check_metadata(store, thread_id, include_archived, operation).await? {
        Ok(())
    } else {
        Err(ThreadStoreError::Unsupported { operation })
    }
}

async fn check_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    operation: &'static str,
) -> ThreadStoreResult<bool> {
    let state_db = store
        .state_db()
        .await
        .ok_or(ThreadStoreError::Unsupported { operation })?;
    let Some(metadata) =
        state_db
            .get_thread(thread_id)
            .await
            .map_err(|err| ThreadStoreError::Internal {
                message: format!("failed to read thread metadata: {err}"),
            })?
    else {
        return Ok(false);
    };
    if metadata.archived_at.is_some() && !include_archived {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("thread {thread_id} is archived"),
        });
    }
    match metadata.history_mode {
        ThreadHistoryMode::Legacy => Err(ThreadStoreError::Unsupported { operation }),
        ThreadHistoryMode::Paginated => Ok(true),
    }
}

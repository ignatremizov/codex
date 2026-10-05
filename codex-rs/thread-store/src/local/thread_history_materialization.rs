//! Reads durable history into bounded batches ending at complete records, each with a checkpoint.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;

use chrono::DateTime;
use codex_app_server_protocol::ThreadHistoryChangeSet;
use codex_app_server_protocol::project_rollout_line;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use tracing::warn;

use super::LocalThreadStore;
use super::rollout_lineage::AncestorReads;
use super::thread_history::ProjectedRolloutLine;
use super::thread_history::ProjectionMode;
use super::thread_history::RolloutProjectionStep;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

#[path = "thread_history_materialization_pipeline.rs"]
mod pipeline;

const SQLITE_PROJECTION_METRIC: &str = "codex.thread_history.sqlite_projection";
const SQLITE_PROJECTION_ANOMALY_METRIC: &str = "codex.thread_history.sqlite_projection.anomaly";
const BATCH_SOURCE_BYTES: u64 = 1024 * 1024;
const BATCH_STEPS: usize = 256;

#[derive(Clone)]
struct ProjectionRollout {
    path: PathBuf,
    reads: AncestorReads,
    include_suffix: bool,
}

#[path = "thread_history_rollback.rs"]
mod rollback;

#[derive(Debug)]
pub(super) enum ProjectionReadOutcome {
    Complete,
    RequiresRebuild,
}

pub(super) async fn materialize_to_sqlite(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
) -> ThreadStoreResult<()> {
    materialize_to_sqlite_with_reads(store, thread_id, rollout_path, &AncestorReads::default())
        .await
}

/// Project this rollout and identify an unreadable ancestor before committing a batch.
pub(super) async fn materialize_to_sqlite_with_reads(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
    reads: &AncestorReads,
) -> ThreadStoreResult<()> {
    materialize_projection(
        store,
        thread_id,
        ProjectionRollout {
            path: rollout_path.to_owned(),
            reads: reads.clone(),
            include_suffix: false,
        },
        /*flushed_len*/ None,
    )
    .await
}

pub(super) async fn refresh_page_projection(
    store: &LocalThreadStore,
    rollout_id: ThreadId,
    rollout_path: &Path,
    reads: &AncestorReads,
) -> ThreadStoreResult<()> {
    if let Some(state) = super::thread_history::projection_state(store, rollout_id).await?
        && super::thread_history::fork_projection_is_current(
            store,
            rollout_id,
            state.next_byte_offset,
            state.next_ordinal,
        )
        .await?
    {
        let current = if let Some(end) = reads.cutoff(rollout_path) {
            state.next_byte_offset >= end.end_byte_offset
                && state.next_ordinal >= end.end_ordinal_exclusive
        } else if store.config.sqlite.prefers_rollback_journal().await {
            false
        } else {
            // WAL-mode writers update history on the append path. A plain file's
            // length still detects a durable suffix left by a failed projection.
            tokio::fs::metadata(rollout_path)
                .await
                .is_ok_and(|metadata| metadata.len() == state.next_byte_offset)
                || rollout_path.extension().is_some_and(|ext| ext == "zst")
        };
        if current {
            return Ok(());
        }
    }
    materialize_to_sqlite_with_reads(store, rollout_id, rollout_path, reads).await
}

pub(super) async fn materialize_durable_suffix(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
    flushed_len: Option<u64>,
) -> ThreadStoreResult<()> {
    materialize_projection(
        store,
        thread_id,
        ProjectionRollout {
            path: rollout_path.to_owned(),
            reads: AncestorReads::default(),
            include_suffix: false,
        },
        flushed_len,
    )
    .await
}

async fn materialize_projection(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout: ProjectionRollout,
    flushed_len: Option<u64>,
) -> ThreadStoreResult<()> {
    if store.state_db.is_none() {
        return Ok(());
    }
    let result = materialize_to_sqlite_with_state_db(store, thread_id, rollout, flushed_len).await;
    record_projection_outcome(&result);
    result
}

async fn materialize_to_sqlite_with_state_db(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout: ProjectionRollout,
    flushed_len: Option<u64>,
) -> ThreadStoreResult<()> {
    let projection_state = super::thread_history::projection_state(store, thread_id).await?;
    let start_offset = projection_state
        .as_ref()
        .map_or(0, |state| state.next_byte_offset);
    if projection_state.is_none()
        && !rollout.reads.tracks(&rollout.path)
        && codex_rollout::existing_rollout_path(&rollout.path)
            .await
            .is_none()
    {
        return Ok(());
    }
    if let Some(state) = &projection_state
        && !super::thread_history::fork_projection_is_current(
            store,
            thread_id,
            state.next_byte_offset,
            state.next_ordinal,
        )
        .await?
    {
        // The existing prefix may have been projected by a binary without fork transcripts.
        // Do not certify that prefix by merely appending a suffix or returning at EOF.
        return rebuild_projection(store, thread_id, rollout, start_offset).await;
    }
    // Even an inherited prefix at its captured end must be certified before this shortcut.
    if start_offset > 0 && Some(start_offset) == flushed_len {
        return Ok(());
    }
    if rollout
        .reads
        .cutoff(&rollout.path)
        .is_some_and(|end| start_offset >= end.end_byte_offset)
    {
        return Ok(());
    }
    let session_meta = codex_rollout::read_session_meta_line(&rollout.path)
        .await
        .map_err(|err| {
            rollout.reads.record_failure(&rollout.path);
            ThreadStoreError::Internal {
                message: format!(
                    "failed to read rollout metadata {}: {err}",
                    rollout.path.display()
                ),
            }
        })?
        .meta;
    let initial_ordinal = session_meta
        .history_base
        .map_or(0, |base| base.end_ordinal_exclusive);
    let offset_is_valid = if let Some(projection_state) = projection_state.as_ref() {
        if start_offset == 0 {
            projection_state.next_ordinal == initial_ordinal
        } else if let Some(expected_previous_ordinal) = projection_state.next_ordinal.checked_sub(1)
        {
            let checkpoint_rollout = rollout.clone();
            tokio::task::spawn_blocking(move || {
                let reader = checkpoint_rollout
                    .reads
                    .open(&checkpoint_rollout.path, || false)?;
                codex_rollout::last_rollout_ordinal_before_offset_in_reader(reader, start_offset)
                    .inspect_err(|_| {
                        checkpoint_rollout
                            .reads
                            .record_failure(&checkpoint_rollout.path)
                    })
            })
            .await
            .map_err(thread_history_error)?
            .map_err(thread_store_io_error)?
                == Some(expected_previous_ordinal)
        } else {
            false
        }
    } else {
        true
    };
    if !offset_is_valid {
        warn!(
            "rebuilding paginated history projection after canonical rollout changed for {thread_id}"
        );
        return rebuild_projection(store, thread_id, rollout, start_offset).await;
    }
    let subagent_history_start_ordinal = session_meta.subagent_history_start_ordinal;
    let expected_ordinal = projection_state
        .as_ref()
        .map_or(initial_ordinal, |state| state.next_ordinal);
    pipeline::read_and_apply(
        store,
        thread_id,
        rollout,
        start_offset,
        expected_ordinal,
        initial_ordinal,
        subagent_history_start_ordinal,
    )
    .await
}

async fn rebuild_projection(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    mut rollout: ProjectionRollout,
    previous_offset: u64,
) -> ThreadStoreResult<()> {
    if store.state_db.is_none() {
        return Ok(());
    }
    let session_meta = codex_rollout::read_session_meta_line(&rollout.path)
        .await
        .map_err(|error| {
            rollout.reads.record_failure(&rollout.path);
            thread_store_io_error(error)
        })?
        .meta;
    let initial_ordinal = session_meta
        .history_base
        .map_or(0, |base| base.end_ordinal_exclusive);
    // An inherited read may repair its prefix, but cannot discard a projected suffix
    // that remains visible when the source thread is opened directly.
    rollout.include_suffix = rollout
        .reads
        .cutoff(&rollout.path)
        .is_some_and(|end| previous_offset > end.end_byte_offset);
    let rollout_path = rollout.path.clone();
    // Read the replacement before opening the transaction. A failed read or projection must
    // leave the previous derived view available, and replacement rows publish atomically.
    let (projections, next_offset) = tokio::task::spawn_blocking(move || {
        // A repair replaces the derived view in one transaction. Ordinary appends
        // continue to use the bounded pipeline and its per-batch checkpoints.
        let mut projections = Vec::new();
        let mut next_offset = 0;
        read_projection_batches(
            &rollout,
            /*start_offset*/ 0,
            initial_ordinal,
            thread_id,
            session_meta.subagent_history_start_ordinal,
            || false,
            |batch, offset| {
                projections.extend(batch);
                next_offset = offset;
                Ok(())
            },
        )?;
        if rollout.include_suffix && next_offset < previous_offset {
            rollout.reads.record_failure(&rollout.path);
            return Err(ThreadStoreError::Conflict {
                message: format!(
                    "rollout {} cannot rebuild its previously projected suffix",
                    rollout.path.display()
                ),
            });
        }
        Ok::<_, ThreadStoreError>((projections, next_offset))
    })
    .await
    .map_err(thread_history_error)??;
    super::thread_history::apply_projection(
        store,
        thread_id,
        Some(rollout_path.as_path()),
        0..next_offset,
        initial_ordinal,
        projections,
        ProjectionMode::Rebuild,
    )
    .await
}

/// Read and project the complete durable prefix in one blocking task.
fn read_projection_batches(
    rollout: &ProjectionRollout,
    start_offset: u64,
    expected_ordinal: u64,
    thread_id: ThreadId,
    subagent_history_start_ordinal: Option<u64>,
    is_cancelled: impl Fn() -> bool,
    mut emit: impl FnMut(Vec<RolloutProjectionStep>, u64) -> ThreadStoreResult<()>,
) -> ThreadStoreResult<ProjectionReadOutcome> {
    let rollout_path = &rollout.path;
    let mut file = match rollout.reads.open(rollout_path, &is_cancelled) {
        Ok(file) => file,
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && start_offset == 0
                && !rollout.reads.tracks(rollout_path) =>
        {
            return Ok(ProjectionReadOutcome::Complete);
        }
        Err(err) => return Err(thread_store_io_error(err)),
    };
    let file_end_offset = match rollout
        .reads
        .cutoff(rollout_path)
        .filter(|_| !rollout.include_suffix)
    {
        Some(end) => end.end_byte_offset,
        None => file.seek(SeekFrom::End(0)).map_err(thread_store_io_error)?,
    };
    let byte_count = file_end_offset.checked_sub(start_offset).ok_or_else(|| {
        rollout.reads.record_failure(rollout_path);
        ThreadStoreError::Internal {
            message: format!(
                "durable rollout shrank before projection: {}",
                rollout_path.display()
            ),
        }
    })?;
    file.seek(SeekFrom::Start(start_offset))
        .map_err(thread_store_io_error)?;
    let exact = rollback::ExactRollbackProjection::read(
        &mut BufReader::new((&mut file).take(byte_count)),
        start_offset,
        &is_cancelled,
    )
    .map_err(|error| {
        if !is_cancelled() {
            rollout.reads.record_failure(rollout_path);
        }
        thread_store_io_error(error)
    })?;
    if start_offset != 0 && exact.contains_exact_marker {
        return Ok(ProjectionReadOutcome::RequiresRebuild);
    }
    file.seek(SeekFrom::Start(start_offset))
        .map_err(thread_store_io_error)?;
    // Freeze this pass at the captured end, without retaining the entire durable suffix.
    let mut reader = BufReader::new(file.take(byte_count));
    let mut line_bytes = Vec::new();
    // Only project the newline-terminated prefix; leave a trailing partial record for the next
    // pass.
    let mut next_ordinal = expected_ordinal;
    let mut next_offset = start_offset;
    let mut line_start_offset = start_offset;
    let mut batch_start_offset = start_offset;
    let mut batch = Vec::new();
    loop {
        if is_cancelled() {
            return Err(thread_store_io_error(std::io::Error::other(
                "rollout read cancelled",
            )));
        }
        // Flush only between complete records: an ordinal gap and its following line must
        // share a checkpoint. Byte-only progress from skipped records also bounds batches.
        if next_offset - batch_start_offset >= BATCH_SOURCE_BYTES || batch.len() >= BATCH_STEPS {
            emit(std::mem::take(&mut batch), next_offset)?;
            batch_start_offset = next_offset;
        }
        line_bytes.clear();
        if reader
            .read_until(b'\n', &mut line_bytes)
            .map_err(thread_store_io_error)?
            == 0
        {
            break;
        }
        if !line_bytes.ends_with(b"\n") {
            break;
        }
        let line_end_offset = line_start_offset
            .checked_add(u64::try_from(line_bytes.len()).map_err(|_| {
                ThreadStoreError::Internal {
                    message: "durable rollout byte offset overflow".to_string(),
                }
            })?)
            .ok_or_else(|| ThreadStoreError::Internal {
                message: "durable rollout byte offset overflow".to_string(),
            })?;
        if line_bytes.iter().all(u8::is_ascii_whitespace) {
            next_offset = line_end_offset;
            line_start_offset = line_end_offset;
            continue;
        }
        let value = match serde_json::from_slice::<serde_json::Value>(&line_bytes) {
            Ok(value) => value,
            Err(err) => {
                warn!(
                    thread_id = %thread_id,
                    rollout_path = %rollout_path.display(),
                    line_start_byte_offset = line_start_offset,
                    line_end_byte_offset = line_end_offset,
                    expected_ordinal = next_ordinal,
                    error = %err,
                    "skipping malformed rollout line during projection"
                );
                record_projection_anomaly(ProjectionAnomaly::MalformedJson);
                next_offset = line_end_offset;
                line_start_offset = line_end_offset;
                continue;
            }
        };
        let raw_ordinal = value.get("ordinal").and_then(serde_json::Value::as_u64);
        let line = match codex_rollout::decode_canonical_rollout_line(value) {
            Ok(Some(line)) => line,
            Ok(None) => {
                next_offset = line_end_offset;
                line_start_offset = line_end_offset;
                continue;
            }
            Err(err) => {
                warn!(
                    thread_id = %thread_id,
                    rollout_path = %rollout_path.display(),
                    line_start_byte_offset = line_start_offset,
                    line_end_byte_offset = line_end_offset,
                    expected_ordinal = next_ordinal,
                    line_ordinal = ?raw_ordinal,
                    error = %err,
                    "skipping unknown rollout line during projection"
                );
                record_projection_anomaly(ProjectionAnomaly::UnknownLine);
                // Unknown records only advance the byte checkpoint. A writer that could not
                // decode this line may have reused its ordinal, so let the next decoded line
                // resolve reuse versus a gap.
                next_offset = line_end_offset;
                line_start_offset = line_end_offset;
                continue;
            }
        };
        let ordinal = match line.ordinal {
            Some(ordinal) => ordinal,
            None => {
                warn!(
                    thread_id = %thread_id,
                    rollout_path = %rollout_path.display(),
                    line_start_byte_offset = line_start_offset,
                    line_end_byte_offset = line_end_offset,
                    expected_ordinal = next_ordinal,
                    "skipping paginated rollout line without an ordinal"
                );
                record_projection_anomaly(ProjectionAnomaly::MissingOrdinal);
                next_offset = line_end_offset;
                line_start_offset = line_end_offset;
                continue;
            }
        };
        if ordinal < next_ordinal {
            warn!(
                thread_id = %thread_id,
                rollout_path = %rollout_path.display(),
                line_start_byte_offset = line_start_offset,
                line_end_byte_offset = line_end_offset,
                expected_ordinal = next_ordinal,
                line_ordinal = ordinal,
                "skipping duplicate or regressed rollout ordinal during projection"
            );
            record_projection_anomaly(ProjectionAnomaly::DuplicateOrRegressedOrdinal);
            next_offset = line_end_offset;
            line_start_offset = line_end_offset;
            continue;
        }
        let is_inherited_subagent_history =
            subagent_history_start_ordinal.is_some_and(|start| ordinal < start);
        let omit_projection =
            is_inherited_subagent_history || exact.removed_offsets.contains(&line_start_offset);
        let changes = if omit_projection {
            ThreadHistoryChangeSet::default()
        } else {
            project_rollout_line(&line)
        };
        let realtime_item = if omit_projection {
            None
        } else {
            line.item.realtime_item().map(std::borrow::Cow::into_owned)
        };
        let fallback_created_at_ms = if changes
            .changed_items
            .iter()
            .any(|change| change.item.started_at_ms.is_none())
            || realtime_item.is_some()
        {
            match DateTime::parse_from_rfc3339(line.timestamp.as_str()) {
                Ok(timestamp) => Some(timestamp.timestamp_millis()),
                Err(err) => {
                    warn!(
                        thread_id = %thread_id,
                        rollout_path = %rollout_path.display(),
                        line_start_byte_offset = line_start_offset,
                        line_end_byte_offset = line_end_offset,
                        expected_ordinal = next_ordinal,
                        line_ordinal = ordinal,
                        error = %err,
                        "skipping rollout line with invalid timestamp during projection"
                    );
                    record_projection_anomaly(ProjectionAnomaly::InvalidTimestamp);
                    let end_ordinal_exclusive =
                        ordinal
                            .checked_add(1)
                            .ok_or_else(|| ThreadStoreError::Internal {
                                message: "rollout ordinal exceeds SQLite integer range".to_string(),
                            })?;
                    batch.push(RolloutProjectionStep::SkippedOrdinalRange {
                        start_ordinal: next_ordinal,
                        end_ordinal_exclusive,
                    });
                    next_ordinal = end_ordinal_exclusive;
                    next_offset = line_end_offset;
                    line_start_offset = line_end_offset;
                    continue;
                }
            }
        } else {
            None
        };
        if ordinal > next_ordinal {
            warn!(
                thread_id = %thread_id,
                rollout_path = %rollout_path.display(),
                line_start_byte_offset = line_start_offset,
                line_end_byte_offset = line_end_offset,
                expected_ordinal = next_ordinal,
                line_ordinal = ordinal,
                skipped_ordinal_start = next_ordinal,
                skipped_ordinal_end_exclusive = ordinal,
                "skipping missing rollout ordinal range during projection"
            );
            record_projection_anomaly(ProjectionAnomaly::ForwardOrdinalGap);
            batch.push(RolloutProjectionStep::SkippedOrdinalRange {
                start_ordinal: next_ordinal,
                end_ordinal_exclusive: ordinal,
            });
        }
        let next_line_ordinal =
            ordinal
                .checked_add(1)
                .ok_or_else(|| ThreadStoreError::Internal {
                    message: "rollout ordinal exceeds SQLite integer range".to_string(),
                })?;
        batch.push(RolloutProjectionStep::Line(Box::new(
            ProjectedRolloutLine {
                ordinal,
                start_byte_offset: line_start_offset,
                end_byte_offset: line_end_offset,
                verifiable: !is_inherited_subagent_history
                    && !matches!(line.item.event_msg(), Some(EventMsg::ThreadRolledBack(_))),
                fallback_created_at_ms,
                changes,
                realtime_item,
            },
        )));
        next_ordinal = next_line_ordinal;
        next_offset = line_end_offset;
        line_start_offset = line_end_offset;
    }
    if reader.get_ref().limit() != 0 {
        return Err(thread_store_io_error(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "durable rollout shrank during projection",
        )));
    }
    if next_offset != batch_start_offset {
        emit(batch, next_offset)?;
    }
    Ok(ProjectionReadOutcome::Complete)
}

#[derive(Clone, Copy)]
enum ProjectionAnomaly {
    MalformedJson,
    UnknownLine,
    MissingOrdinal,
    DuplicateOrRegressedOrdinal,
    ForwardOrdinalGap,
    InvalidTimestamp,
}

impl ProjectionAnomaly {
    fn tag(self) -> &'static str {
        match self {
            Self::MalformedJson => "malformed_json",
            Self::UnknownLine => "unknown_line",
            Self::MissingOrdinal => "missing_ordinal",
            Self::DuplicateOrRegressedOrdinal => "duplicate_or_regressed_ordinal",
            Self::ForwardOrdinalGap => "forward_ordinal_gap",
            Self::InvalidTimestamp => "invalid_timestamp",
        }
    }
}

fn record_projection_outcome(result: &ThreadStoreResult<()>) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };
    let outcome = if result.is_ok() { "success" } else { "error" };
    let _ = metrics.counter(
        SQLITE_PROJECTION_METRIC,
        /*inc*/ 1,
        &[("outcome", outcome)],
    );
}

fn record_projection_anomaly(anomaly: ProjectionAnomaly) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };
    let _ = metrics.counter(
        SQLITE_PROJECTION_ANOMALY_METRIC,
        /*inc*/ 1,
        &[("kind", anomaly.tag())],
    );
}

fn thread_history_error(err: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to project thread history: {err}"),
    }
}

fn thread_store_io_error(err: std::io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: err.to_string(),
    }
}

#[cfg(test)]
#[path = "thread_history_materialization_tests.rs"]
mod tests;

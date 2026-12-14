//! Owns the display-only summary across remote request, installation, and publication.

use super::PublishedCompaction;
use super::session::Session;
use super::step_context::StepContext;
use super::turn_context::TurnContext;
use crate::codex_delegate::compaction::SummarySource;
use crate::compact_handoff_summary::CheckpointComparison;
use crate::compact_handoff_summary::RemoteCompactionHandoff;
use crate::compact_handoff_summary::reconcile_summary;
use codex_history::RolloutItem;
use codex_login::AuthOwner;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::error::CodexErr;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::ContextCompactionSummaryUpdatedEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
use tokio_util::task::TaskTracker;

#[derive(Default)]
pub(super) struct CompactionPresentationState {
    pub(super) tasks: TaskTracker,
    /// Cancel work on rollback or shutdown without tying it to a sampling turn's lifetime.
    pub(super) history_epoch: CancellationToken,
}

/// Dropping an uninstalled attempt cancels its helper and cannot publish anything.
pub(crate) struct PendingCompactionSummary {
    installed: oneshot::Sender<InstalledSummary>,
    cancel_if_discarded: DropGuard,
}

struct InstalledSummary {
    completed: ItemCompletedEvent,
    comparison: Option<CheckpointComparison>,
}

impl PendingCompactionSummary {
    pub(crate) async fn start(
        sess: &Arc<Session>,
        turn: &Arc<TurnContext>,
        source: SummarySource,
        auth_owner: Option<AuthOwner>,
        source_history_version: u64,
    ) -> Option<Self> {
        let state = sess.state.lock().await;
        if state.shutting_down
            || state.history.history_version() != source_history_version
            || sess.services.model_client.auth_owner() != auth_owner
        {
            return None;
        }
        let presentation = &state.async_compaction.presentation;
        let epoch = presentation.history_epoch.clone();
        let cancellation = epoch.child_token();
        let cancel_if_discarded = cancellation.clone().drop_guard();
        let (installed, installation) = oneshot::channel::<InstalledSummary>();
        let sess = Arc::clone(sess);
        let turn = Arc::clone(turn);
        let originator = AuthStorageOriginator::from_client_name(&turn.originator);
        // Register while holding session state so shutdown cannot miss a launching helper.
        presentation.tasks.spawn(originator.scope(async move {
            let mut auth_changes = auth_owner.as_ref().map(AuthOwner::changes);
            let auth_invalidated = async {
                if let (Some(changes), Some(owner)) = (auth_changes.as_mut(), auth_owner.as_ref()) {
                    while owner.is_current() && changes.changed().await.is_ok() {}
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let work = async {
                let mut result =
                    crate::compact_handoff_summary::summarize_remote_compaction_handoff(
                        &sess,
                        &turn,
                        source,
                        auth_owner.clone(),
                        &cancellation,
                    )
                    .await;
                let InstalledSummary {
                    completed,
                    comparison,
                } = installation.await.ok()?;
                if let Some(comparison) = comparison
                    && let RemoteCompactionHandoff::Decoded(summary) = &mut result
                    && !cancellation.is_cancelled()
                {
                    let report = reconcile_summary(
                        &sess,
                        comparison,
                        summary,
                        auth_owner.clone(),
                        &cancellation,
                    )
                    .await;
                    summary.push_str("\n\n## Checkpoint reconciliation\n\n");
                    summary.push_str(
                        report
                            .ok()
                            .flatten()
                            .as_deref()
                            .unwrap_or("Checkpoint comparison unavailable."),
                    );
                }
                Some((completed, result))
            };
            tokio::pin!(work);
            let result = tokio::select! {
                biased;
                () = auth_invalidated => {
                    cancellation.cancel();
                    // Await actual disposal of the isolated actor, not just its cancellation.
                    work.await
                }
                result = &mut work => result,
            };
            let Some((installed, result)) = result else {
                return;
            };
            if let Err(error) = sess
                .publish_compaction_summary(installed, result, &epoch, auth_owner.clone())
                .await
            {
                tracing::warn!(%error, "could not publish compaction summary");
            }
        }));
        Some(Self {
            installed,
            cancel_if_discarded,
        })
    }

    pub(crate) async fn attach(
        self,
        sess: &Session,
        turn: &TurnContext,
        mut item: codex_protocol::items::ContextCompactionItem,
        replacement: &StepContext,
        checkpoint: PublishedCompaction,
    ) {
        item.summary_pending = true;
        let completed = sess
            .prepare_turn_item_completed_event(
                turn,
                TurnItem::ContextCompaction(item),
                /*content_token_count*/ None,
                /*user_input_extension_data*/ None,
            )
            .await;
        // Emit the one actual lifecycle completion before admitting its presentation update.
        sess.send_event(turn, EventMsg::ItemCompleted(completed.clone()))
            .await;
        let Self {
            installed,
            cancel_if_discarded,
        } = self;
        let _ = cancel_if_discarded.disarm();
        let config = &replacement.turn.config;
        let comparison = config
            .remote_compaction_reconcile
            .then(|| CheckpointComparison {
                checkpoint,
                turn: Arc::clone(&replacement.turn),
                settings: Arc::clone(&replacement.settings),
                identities: replacement.agent_identities.clone(),
            });
        let _ = installed.send(InstalledSummary {
            completed,
            comparison,
        });
    }
}

impl Session {
    async fn publish_compaction_summary(
        &self,
        completed: ItemCompletedEvent,
        result: RemoteCompactionHandoff,
        epoch: &CancellationToken,
        auth_owner: Option<AuthOwner>,
    ) -> codex_protocol::error::Result<()> {
        let TurnItem::ContextCompaction(mut item) = completed.item else {
            unreachable!("only a compaction item can own its summary");
        };
        let _permit = self.acquire_history_publication_barrier().await?;
        item.summary_pending = false;
        if !epoch.is_cancelled() && self.services.model_client.auth_owner() == auth_owner {
            match result {
                RemoteCompactionHandoff::Skipped => {}
                RemoteCompactionHandoff::Decoded(summary) => item.summary = Some(summary),
                RemoteCompactionHandoff::Failed(error) => {
                    item.decode_error = Some(error.to_owned())
                }
            }
        }
        // On invalidation, clear pending presentation without publishing the discarded text.
        // The reducer must ignore an update for an item removed by rollback.
        let mut update = ContextCompactionSummaryUpdatedEvent {
            turn_id: completed.turn_id.clone(),
            item,
            started_at_ms: completed.started_at_ms,
            completed_at_ms: completed.completed_at_ms,
        };
        // A best-effort display write does not mutate live model history, so a failed
        // write drops the text without quarantining the entire conversation.
        let persisted = match self.live_thread() {
            Some(live) => live
                .append_items_and_flush_canonical(&[RolloutItem::EventMsg(
                    EventMsg::ContextCompactionSummaryUpdated(update.clone()),
                )])
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string())),
            None => Ok(()),
        };
        // The history permit orders append and the unbounded notification with rollback.
        // Auth can change independently of that permit; suppress stale live text after I/O.
        if persisted.is_err() || self.services.model_client.auth_owner() != auth_owner {
            update.item.summary = None;
            update.item.decode_error = None;
        }
        self.deliver_event_raw(Event {
            id: completed.turn_id,
            msg: EventMsg::ContextCompactionSummaryUpdated(update),
        })
        .await;
        persisted
    }
}

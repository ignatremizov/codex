//! Handles persistent thread-settings updates and serializes their persistence
//! with checkpoints written directly to storage.

use super::durable_context::PublicationBatch;
use super::session::Session;
use super::session::SessionSettingsUpdate;
use super::step_settings::StepSettingsUpdate;
use crate::WithTurnExtensionData;
use codex_history::RolloutItem;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_thread_store::ThreadStoreResult;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::oneshot;

impl Session {
    /// Persist before publishing so a failed write cannot change the running catalog.
    pub(crate) async fn replace_dynamic_tools(
        &self,
        tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
    ) -> CodexResult<()> {
        let permit = acquire_persistence_lock(self).await;
        self.check_history_publication()?;
        if self.live_thread().is_some() {
            let config = self.get_config().await;
            if !config.allow_persistent_dynamic_tool_updates {
                return Err(CodexErr::UnsupportedOperation(
                    "The host has disabled dynamic tool updates for persistent threads.".into(),
                ));
            }
        }
        let items = vec![RolloutItem::DynamicToolsUpdated {
            thread_id: self.thread_id(),
            tools: tools.clone(),
        }];
        let tools = Arc::from(tools);
        let receiver = self.dispatch_history_publication(
            permit,
            items,
            Vec::new(),
            /*acknowledgement*/ None,
            move |state| {
                state.persisted_dynamic_tools = Arc::clone(&tools);
                state.session_configuration.dynamic_tools = tools;
            },
        )?;
        self.publication_result(receiver).await
    }

    /// Captures and flushes current settings under the shared persistence permit.
    pub(crate) async fn checkpoint_thread_settings(&self) -> ThreadStoreResult<()> {
        let permit = acquire_persistence_lock(self).await;
        let result = match self.dispatch_history_publication(
            permit,
            vec![RolloutItem::EventMsg(applied_event(self).await)],
            Vec::new(),
            /*acknowledgement*/ None,
            |_| (),
        ) {
            Ok(receiver) => self.publication_result(receiver).await,
            Err(error) => Err(error),
        };
        result.map_err(|error| codex_thread_store::ThreadStoreError::Internal {
            message: error.to_string(),
        })
    }
}

/// Publishes standalone settings before replying and delivering the live event.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "the active-turn guard makes continuation invalidation atomic with turn admission"
)]
pub(super) async fn update(
    session: &Session,
    submission_id: String,
    overrides: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    mut reply: Option<oneshot::Sender<CodexResult<()>>>,
) {
    let has_direct_reply = reply.is_some();
    let mut updates = prepare_update(overrides, &session.services.selected_capability_roots);
    updates.persist_effort = updates.step_settings.effort.is_some()
        || updates.step_settings.collaboration_mode.is_some();
    updates.host_acceptance_in_reply = has_direct_reply;
    let result = async {
        let permit = acquire_persistence_lock(session).await;
        session.check_history_publication()?;
        let Some(commit) = session
            .update_settings_if_with_permit(updates, |_, _| true, &permit)
            .await
            .map_err(|error| {
                CodexErr::InvalidRequest(format!("invalid thread settings override: {error}"))
            })?
        else {
            unreachable!("unconditional settings update");
        };
        // A registered running task retains its lineage for recovery after a daemon restart.
        // Reservations and finishing turns have no interrupted work to continue.
        {
            let active_turn = session.active_turn.lock().await;
            if active_turn.as_ref().is_none_or(|turn| turn.task.is_none()) {
                session.state.lock().await.last_started_turn_id = None;
            }
        }
        let publication_reply = match (reply.take(), commit.host_acceptance) {
            (Some(reply), Some(acceptance)) => Some(reply_after_host_acceptance(reply, acceptance)),
            (reply, _) => reply,
        };
        emit_applied(
            session,
            permit,
            submission_id.clone(),
            commit.snapshot,
            publication_reply,
        )
        .await
    }
    .await;
    if let Err(error) = result {
        if let Some(reply) = reply {
            let _ = reply.send(Err(error));
        } else if !has_direct_reply {
            let mut event = error.to_error_event(/*message_prefix*/ None);
            if matches!(error.details(), CodexErrorDetails::InvalidRequest(_)) {
                event.codex_error_info = Some(CodexErrorInfo::BadRequest);
            }
            session
                .send_event_raw(Event {
                    id: submission_id,
                    msg: EventMsg::Error(event),
                })
                .await;
        }
        // After dispatch the worker owns a direct reply, including failure delivery.
    }
}

/// Converts protocol overrides into the internal settings update shape.
pub(super) fn prepare_update(
    overrides: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    roots: &[SelectedCapabilityRoot],
) -> SessionSettingsUpdate {
    let WithTurnExtensionData {
        request: overrides,
        turn_extension_init,
    } = overrides.into();
    let ThreadSettingsOverrides {
        request_country,
        environments: environment_requests,
        runtime_workspace_roots,
        profile_workspace_roots,
        approval_policy,
        approvals_reviewer,
        sandbox_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        model,
        effort,
        summary,
        service_tier,
        collaboration_mode,
        personality,
        disabled_plugin_ids,
    } = overrides;
    SessionSettingsUpdate {
        turn_extension_init,
        step_settings: StepSettingsUpdate {
            request_country,
            model,
            effort,
            collaboration_mode,
            reasoning_summary: summary,
            service_tier,
            personality,
            approval_policy,
            approvals_reviewer,
        },
        environments: environment_requests.map(|requests| requests.select(roots)),
        runtime_workspace_roots,
        profile_workspace_roots,
        sandbox_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        disabled_plugin_ids,
        ..Default::default()
    }
}

/// Orders checkpoint publication with settings and history writes that must survive replay.
pub(super) async fn acquire_persistence_lock(session: &Session) -> OwnedSemaphorePermit {
    session
        .thread_settings_persistence
        .clone()
        .acquire_owned()
        .await
        .unwrap_or_else(|_| unreachable!("thread settings persistence semaphore is never closed"))
}

/// Applies persistent settings and emits the resulting thread-owned snapshot.
pub(super) async fn apply_update(
    session: &Session,
    submission_id: String,
    updates: SessionSettingsUpdate,
) -> CodexResult<()> {
    let settings_guard = acquire_persistence_lock(session).await;
    session.check_history_publication()?;
    let Some(commit) = session
        .update_settings_if_with_permit(updates, |_, _| true, &settings_guard)
        .await
        .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?
    else {
        unreachable!("unconditional settings update");
    };
    emit_applied(
        session,
        settings_guard,
        submission_id,
        commit.snapshot,
        /*reply*/ None,
    )
    .await
}

/// Emits the snapshot published by one successful settings update.
pub(super) async fn emit_applied(
    session: &Session,
    permit: OwnedSemaphorePermit,
    submission_id: String,
    snapshot: ThreadSettingsSnapshot,
    reply: Option<oneshot::Sender<CodexResult<()>>>,
) -> CodexResult<()> {
    let msg = EventMsg::ThreadSettingsApplied(ThreadSettingsAppliedEvent {
        thread_id: Some(session.thread_id()),
        thread_settings: snapshot,
    });
    let persist = match session.current_rollout_path().await {
        Ok(Some(path)) => codex_rollout::existing_rollout_path(&path).await.is_some(),
        Ok(None) => true,
        Err(error) => {
            tracing::warn!("failed to check settings persistence path: {error}");
            true
        }
    };
    let items = if persist {
        vec![RolloutItem::EventMsg(msg.clone())]
    } else {
        Vec::new()
    };
    let receiver = session.dispatch_history_publication_with_events(
        permit,
        PublicationBatch {
            reply,
            persist_context: None,
            raw_event_guardian_thread_id: None,
            trace_raw_acceptance: false,
            mark_memory_polluted: false,
            rollout: items,
            events: vec![Event {
                id: submission_id,
                msg,
            }],
        },
        Vec::new(),
        /*acknowledgement*/ None,
        |_| (),
    )?;
    session.publication_result(receiver).await
}

/// Builds a current thread-owned snapshot for storage checkpoints.
pub(super) async fn applied_event(session: &Session) -> EventMsg {
    EventMsg::ThreadSettingsApplied(ThreadSettingsAppliedEvent {
        thread_id: Some(session.thread_id()),
        thread_settings: session.thread_settings_snapshot().await,
    })
}

/// Waits for both durable local publication and host acceptance without blocking submissions.
fn reply_after_host_acceptance(
    mut reply: oneshot::Sender<CodexResult<()>>,
    acceptance: futures::future::Shared<futures::future::BoxFuture<'static, Result<(), String>>>,
) -> oneshot::Sender<CodexResult<()>> {
    let (publication_reply, published) = oneshot::channel::<CodexResult<()>>();
    tokio::spawn(async move {
        let completion = async move {
            published.await.map_err(|_| {
                CodexErr::Fatal("settings publication lost its acceptance receipt".into())
            })??;
            acceptance.await.map_err(|error| {
                CodexErr::from(std::io::Error::other(format!(
                    "service tier committed locally; host acceptance unconfirmed: {error}"
                )))
            })
        };
        tokio::select! {
            _ = reply.closed() => {}
            result = completion => {
                let _ = reply.send(result);
            }
        }
    });
    publication_reply
}

#[cfg(test)]
#[path = "thread_settings_host_acceptance_tests.rs"]
mod host_acceptance_tests;

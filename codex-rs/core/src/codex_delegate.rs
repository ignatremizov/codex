use std::sync::Arc;

use crate::session::Submission;
use async_channel::Sender;
use codex_async_utils::OrCancelExt;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_user_input::ResolvedUserInput;
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::config::Constrained;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::ForkPersistence;
use crate::session::GitEnrichmentPolicy;
use crate::session::SUBMISSION_CHANNEL_CAPACITY;
use crate::session::SessionIo;
use crate::session::SessionSpawnArgs;
use crate::session::SubmissionAdmission;
use crate::session::emit_subagent_session_started;
use crate::session::session::Session;
use crate::session::startup::SessionStartup;
use crate::session::startup::SessionStartupGuard;
use crate::session::turn_context::TurnContext;
use codex_history::HistoryInitialization;
use codex_history::InitialHistory;
use codex_login::AuthManager;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::turn_input::TurnInputMode;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;

pub(crate) mod compaction;

#[cfg(test)]
use crate::session::completed_session_loop_termination;

#[derive(Clone, Copy)]
enum DelegateShutdown {
    BestEffort,
    Durable,
}

/// Start an interactive sub-Codex thread and return its runtime and IO channels.
///
/// Delegates never request approvals, and the returned IO yields their public events.
/// Its submission channel accepts additional `Op`s for the sub-agent.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_codex_thread_interactive(
    mut config: Config,
    auth_manager: Arc<AuthManager>,
    models_manager: SharedModelsManager,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    parent_environments: TurnEnvironmentSnapshot,
    cancel_token: CancellationToken,
    subagent_source: SubAgentSource,
    isolation: codex_extension_api::SessionIsolation,
    initial_history: Option<InitialHistory>,
    git_enrichment_policy: GitEnrichmentPolicy,
    windows_sandbox_proxy_settings_mode: codex_sandboxing::WindowsSandboxProxySettingsMode,
) -> Result<(Arc<Session>, SessionIo), CodexErr> {
    if config.permissions.approval_policy.value() != AskForApproval::Never {
        return Err(CodexErr::InvalidRequest(
            "Codex delegates require approval policy `never`".to_string(),
        ));
    }
    // Do not let admission or a ready startup error win over prior cancellation.
    if cancel_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    config.permissions.approval_policy = Constrained::allow_only(AskForApproval::Never);
    config.model_provider.supports_websockets &= parent_session
        .services
        .model_client
        .responses_websocket_enabled();

    let conversation_history = initial_history.unwrap_or(InitialHistory::New);
    let forked_from_thread_id = conversation_history.forked_from_id();
    let history_initialization = if matches!(&conversation_history, InitialHistory::Forked(_))
        && forked_from_thread_id == Some(parent_session.thread_id)
    {
        HistoryInitialization::WarmFork
    } else {
        HistoryInitialization::from_history(&conversation_history)
    };
    let runtime = parent_session.services.local_agent_runtime.clone();
    let startup = Arc::new(SessionStartup::default());
    startup.hold_membership(runtime.admit_start()?);
    let startup_guard = SessionStartupGuard::new(Arc::clone(&startup));
    let instructions = parent_session.inherited_instructions().await;
    let session_source = SessionSource::SubAgent(subagent_source.clone());
    let is_guardian_reviewer = crate::guardian::is_basic_session_source(&session_source);
    let extensions = if isolation == codex_extension_api::SessionIsolation::Isolated {
        codex_extension_api::empty_extension_registry()
    } else {
        Arc::clone(&parent_session.services.extensions)
    };
    let mut thread_extension_init = codex_extension_api::ExtensionDataInit::default();
    thread_extension_init.insert(isolation);
    if config.guardian_model_provider.is_some()
        && Arc::ptr_eq(&auth_manager, &parent_session.services.auth_manager)
        && let Some(context) = parent_session
            .services
            .thread_extension_data
            .get::<crate::guardian::GuardianInferenceContext>()
    {
        thread_extension_init.insert((*context).clone());
    }
    let spawn = Session::spawn(SessionSpawnArgs {
        child_service_tier: None,
        attached_thread: false,
        startup: Some(Arc::clone(&startup)),
        config,
        request_country: parent_ctx.request_country().clone(),
        prompt_cache_key: parent_session
            .services
            .model_client
            .prompt_cache_key_policy(),
        allow_provider_model_fallback: false,
        instructions,
        installation_id: parent_session.installation_id.clone(),
        auth_manager,
        runtime_auth: parent_session.services.runtime_auth.clone(),
        models_manager,
        git_root_discovery: Arc::clone(&parent_session.services.git_root_discovery),
        environment_manager: parent_session
            .services
            .turn_environments
            .environment_manager(),
        skills_service: Arc::clone(&parent_session.services.skills_service),
        plugins_manager: Arc::clone(&parent_session.services.plugins_manager),
        mcp_manager: Arc::clone(&parent_session.services.mcp_manager),
        network_proxy_hosting: parent_session.services.network_proxy_hosting,
        code_mode_session_provider: parent_session.services.code_mode_service.session_provider(),
        extensions,
        conversation_history,
        create_preparation: None,
        resume_preparation: None,
        history_initialization,
        disabled_plugin_ids: (isolation == codex_extension_api::SessionIsolation::Inherit)
            .then(|| parent_ctx.disabled_plugin_ids.clone()),
        requested_history_mode: None,
        fork_persistence: ForkPersistence::Copied,
        session_source,
        forked_from_thread_id,
        parent_thread_id: Some(parent_session.thread_id),
        thread_source: Some(if is_guardian_reviewer {
            ThreadSource::GuardianReview
        } else {
            ThreadSource::Subagent
        }),
        originator: parent_ctx.originator.clone(),
        agent_control: crate::agent::control::AgentControlInit::Provided {
            control: Arc::clone(&parent_session.services.agent_control),
            runtime,
        },
        dynamic_tools: Vec::new(),
        metrics_service_name: None,
        user_shell_override: None,
        inherited_environments: Some(parent_environments.clone()),
        inherited_model_id_mapping: Some(Arc::clone(&parent_session.services.model_id_mapping)),
        inherited_exec_policy: Some(Arc::clone(&parent_session.services.exec_policy)),
        parent_rollout_thread_trace: codex_rollout_trace::ThreadTraceContext::disabled(),
        parent_trace: None,
        environment_requests: parent_environments
            .to_selections()
            .into_iter()
            .map(TurnEnvironmentSelection::into_request)
            .collect(),
        thread_extension_init,
        turn_extension_init: Default::default(),
        client_mcp_extensions: parent_session.services.client_mcp_extensions.clone(),
        reserved_thread_id: None,
        analytics_events_client: Some(parent_session.services.analytics_events_client.clone()),
        image_store: Arc::clone(&parent_session.services.image_store),
        thread_store: Arc::clone(&parent_session.services.thread_store),
        attestation_provider: parent_session.services.attestation_provider.clone(),
        external_time_provider: Some(Arc::clone(&parent_session.services.time_provider)),
        inherited_multi_agent_version: Some(MultiAgentVersion::Disabled),
        git_enrichment_policy,
        windows_sandbox_proxy_settings_mode,
    });
    let spawn_result = if is_guardian_reviewer {
        spawn.await
    } else {
        match spawn.or_cancel(&cancel_token).await {
            Ok(result) => result,
            Err(error) => Err(error.into()),
        }
    };
    let (session, io) = match spawn_result {
        Ok(spawned) => spawned,
        Err(error) => {
            startup_guard.cleanup().await;
            return Err(error);
        }
    };
    let thread_config = session.thread_config_snapshot().await;
    let client_metadata = parent_session.app_server_client_metadata().await;
    emit_subagent_session_started(
        &session.services.analytics_events_client,
        client_metadata,
        session.session_id(),
        session.thread_id(),
        Some(parent_session.thread_id),
        thread_config,
        subagent_source,
        /*resumed_created_at*/ None,
    );
    let mode = if is_guardian_reviewer {
        DelegateShutdown::Durable
    } else {
        DelegateShutdown::BestEffort
    };
    startup.release_membership();
    startup_guard.disarm();
    Ok((
        session,
        forward_session_io_with_shutdown(Arc::new(io), cancel_token, mode),
    ))
}

/// Keeps delegate IO cancellation identical for standalone and manager-owned reviewers.
#[cfg(test)]
pub(crate) fn forward_session_io(io: Arc<SessionIo>, cancel_token: CancellationToken) -> SessionIo {
    forward_session_io_with_shutdown(io, cancel_token, DelegateShutdown::BestEffort)
}

fn forward_session_io_with_shutdown(
    io: Arc<SessionIo>,
    cancel_token: CancellationToken,
    mode: DelegateShutdown,
) -> SessionIo {
    let (tx_sub, rx_sub) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
    // Use a child token so parent cancel cascades but we can scope it to this task
    let cancel_token_events = cancel_token.child_token();

    // Forward public events from the sub-agent to the consumer.
    let caller_io = SessionIo {
        // Acceptance must transfer directly to the session loop. An intermediate
        // cancellable queue could lose a rollback after admission was reserved.
        tx_sub: io.tx_sub.clone(),
        session: io.session.clone(),
        submission_admission: Arc::clone(&io.submission_admission),
        rx_event: rx_sub,
        agent_status: io.agent_status.clone(),
        session_loop_termination: io.session_loop_termination.clone(),
    };
    let io_for_events = Arc::clone(&io);
    tokio::spawn(async move {
        forward_events(io_for_events, tx_sub, cancel_token_events, mode).await;
    });

    caller_io
}

/// Convenience wrapper for one-time use with an initial prompt.
///
/// Internally calls the interactive variant, then immediately submits the provided input.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_codex_thread_one_shot(
    config: Config,
    auth_manager: Arc<AuthManager>,
    models_manager: SharedModelsManager,
    input: Vec<ResolvedUserInput>,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    cancel_token: CancellationToken,
    subagent_source: SubAgentSource,
    final_output_json_schema: Option<Value>,
    initial_history: Option<InitialHistory>,
) -> Result<(Arc<Session>, SessionIo), CodexErr> {
    // Use a child token so we can stop the delegate after completion without
    // requiring the caller to cancel the parent token.
    let child_cancel = cancel_token.child_token();
    let parent_turn_id = parent_ctx.sub_id.clone();
    let parent_environments = parent_ctx.initial_environments.clone();
    let root_turn_id = parent_ctx.turn_metadata_state.root_turn_id();
    let (session, io) = Box::pin(run_codex_thread_interactive(
        config,
        auth_manager,
        models_manager,
        parent_session,
        parent_ctx,
        parent_environments,
        child_cancel.clone(),
        subagent_source,
        codex_extension_api::SessionIsolation::Inherit,
        initial_history,
        GitEnrichmentPolicy::Fresh,
        codex_sandboxing::WindowsSandboxProxySettingsMode::Reconcile,
    ))
    .await?;

    // Send the initial input to kick off the one-shot turn.
    let submission = io
        .submit_turn_input(
            TurnInputRequest::user_input(input).on_start(TurnStartOptions {
                final_output_json_schema,
                service_tier: None,
                parent_turn_id: Some(parent_turn_id),
                root_turn_id,
                ..Default::default()
            }),
            TurnInputMode::StartIfIdle,
        )
        .await?;
    match submission {
        TurnInputSubmission::Started { .. } => {}
        submission => {
            return Err(CodexErr::InvalidRequest(format!(
                "delegate turn input was not started: {submission:?}"
            )));
        }
    }

    // Bridge events so we can observe completion and shut down automatically.
    let (tx_bridge, rx_bridge) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
    let ops_tx = io.tx_sub.clone();
    let agent_status = io.agent_status.clone();
    let session_loop_termination = io.session_loop_termination.clone();
    let io = Arc::new(io);
    let submission_admission = Arc::new(SubmissionAdmission::forwarding_to(Arc::clone(&io)));
    let submission_session = io.session.clone();
    let io_for_bridge = io;
    tokio::spawn(async move {
        while let Ok(event) = io_for_bridge.next_event().await {
            let should_shutdown = matches!(
                event.msg,
                EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)
            );
            let _ = tx_bridge.send(event).await;
            if should_shutdown {
                let _ = ops_tx
                    .send(
                        Submission {
                            id: "shutdown".to_string(),
                            op: Op::Shutdown.into(),
                            turn_extension_init: None,
                            trace: None,
                            parent_turn_id: None,
                            root_turn_id: None,
                            residency_guard: None,
                            message_delivery: None,
                        }
                        .into(),
                    )
                    .await;
                child_cancel.cancel();
                break;
            }
        }
    });

    // For one-shot usage, return a closed `tx_sub` so callers cannot submit
    // additional ops after the initial request. Create a channel and drop the
    // receiver to close it immediately.
    let (tx_closed, rx_closed) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
    drop(rx_closed);

    Ok((
        session,
        SessionIo {
            rx_event: rx_bridge,
            tx_sub: tx_closed,
            session: submission_session,
            submission_admission,
            agent_status,
            session_loop_termination,
        },
    ))
}

async fn forward_events(
    io: Arc<SessionIo>,
    tx_sub: Sender<Event>,
    cancel_token: CancellationToken,
    shutdown_mode: DelegateShutdown,
) {
    let cancelled = cancel_token.cancelled();
    tokio::pin!(cancelled);

    loop {
        tokio::select! {
            _ = &mut cancelled => {
                shutdown_delegate(&io, shutdown_mode).await;
                break;
            }
            event = io.next_event() => {
                let event = match event {
                    Ok(event) => event,
                    Err(_) => break,
                };
                match event {
                    Event {
                        id: _,
                        msg:
                            EventMsg::TokenCount(_)
                            | EventMsg::SessionConfigured(_)
                            | EventMsg::McpStartupUpdate(_)
                            | EventMsg::McpStartupComplete(_),
                    } => {}
                    other => {
                        if !forward_event_or_shutdown(&io, &tx_sub, &cancel_token, other, shutdown_mode).await
                        {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Ask the delegate to stop and drain its events so background sends do not hit a closed channel.
async fn shutdown_delegate(io: &SessionIo, mode: DelegateShutdown) {
    if matches!(mode, DelegateShutdown::Durable) {
        let shutdown = io.shutdown_durably_and_wait();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                result = &mut shutdown => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "delegate durable shutdown remains retryable");
                    }
                    break;
                }
                event = io.next_event() => {
                    if event.is_err() {
                        if let Err(error) = shutdown.await {
                            tracing::warn!(%error, "delegate durable shutdown acknowledgement failed");
                        }
                        break;
                    }
                }
            }
        }
        return;
    }
    let _ = io.submit(Op::Interrupt).await;
    let _ = io.submit(Op::Shutdown).await;

    let _ = timeout(Duration::from_millis(500), async {
        while let Ok(event) = io.next_event().await {
            if matches!(
                event.msg,
                EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_)
            ) {
                break;
            }
        }
    })
    .await;
}

async fn forward_event_or_shutdown(
    io: &SessionIo,
    tx_sub: &Sender<Event>,
    cancel_token: &CancellationToken,
    event: Event,
    shutdown_mode: DelegateShutdown,
) -> bool {
    match tx_sub.send(event).or_cancel(cancel_token).await {
        Ok(Ok(())) => true,
        _ => {
            shutdown_delegate(io, shutdown_mode).await;
            false
        }
    }
}

#[cfg(test)]
#[path = "codex_delegate_tests.rs"]
mod tests;

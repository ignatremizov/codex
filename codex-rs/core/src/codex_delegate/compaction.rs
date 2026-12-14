//! A decoder attempt owns startup and shutdown, including when its caller disappears.
//! This deliberately does not alter the lifecycle of ordinary delegates.

use std::sync::Arc;

use crate::Prompt;
use crate::agents_md_manager::SessionInstructions;
use crate::config::Config;
use crate::config::RemoteCompactionHandoffInput;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::ForkPersistence;
use crate::session::GitEnrichmentPolicy;
use crate::session::SessionSpawnArgs;
use crate::session::session::Session;
use crate::session::startup::SessionStartup;
use crate::session::turn_context::TurnContext;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::SessionIsolation;
use codex_extension_api::ToolPolicy;
use codex_history::HistoryInitialization;
use codex_history::InitialHistory;
use codex_login::AuthOwner;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::turn_input::TurnInputMode;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;
use codex_tools::ToolSpec;
use futures::FutureExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The isolated display helper suppresses automatic compaction and pins its request owner.
#[derive(Debug)]
pub(crate) struct CompactionDecoder {
    pub(crate) auth_owner: Option<AuthOwner>,
    pub(crate) prefix_thread_id: Option<ThreadId>,
    source: Arc<SummarySource>,
}

#[derive(Debug)]
pub(crate) enum SummarySource {
    Remote { prompt: Arc<Prompt>, model: String },
    Prepared(Vec<ResponseItem>),
}

impl CompactionDecoder {
    /// Use the already projected conversation without replaying it through another thread's
    /// history normalization, identity projection, or context-window maintenance.
    pub(crate) fn prepend_source(
        &self,
        prompt: &mut Prompt,
        input: RemoteCompactionHandoffInput,
        model_slug: &str,
        modalities: &[InputModality],
    ) {
        prompt.base_instructions.text.clear();
        let mut history = match self.source.as_ref() {
            SummarySource::Remote {
                prompt: source,
                model,
            } => {
                if input.developer_instructions {
                    prompt.base_instructions = source.base_instructions.clone();
                }
                if input.developer_instructions && model == model_slug {
                    // Copy client-side declarations for prefix reuse, never live bindings or
                    // hosted tools. The helper has no handlers and sends tool_choice=none.
                    prompt.tools = source
                        .tools
                        .iter()
                        .filter(|tool| {
                            matches!(
                                tool,
                                ToolSpec::Function(_)
                                    | ToolSpec::Namespace(_)
                                    | ToolSpec::Freeform(_)
                            )
                        })
                        .cloned()
                        .collect();
                }
                prompt.prompt_cache_ttl = source.prompt_cache_ttl;
                let items = source.input.iter().filter(|item| {
                    model == model_slug || !matches!(item, ResponseItem::AdditionalTools { .. })
                });
                crate::compact_handoff_input::project(items, input)
            }
            SummarySource::Prepared(items) => items
                .iter()
                .filter(|item| !matches!(item, ResponseItem::AdditionalTools { .. }))
                .cloned()
                .collect(),
        };
        // The helper may be a different model. Preserve the frozen items and their
        // annotations whenever the helper accepts the original media.
        crate::context_manager::strip_images_when_unsupported(
            modalities,
            history.iter_mut().filter(|item| match item {
                ResponseItem::Message { content, .. } => content
                    .iter()
                    .any(|part| matches!(part, ContentItem::InputImage { .. })),
                _ => true,
            }),
        );
        crate::context_manager::strip_audio_when_unsupported(
            modalities,
            history
                .iter_mut()
                .filter(|item| item.audio_parts().next().is_some()),
        );
        history.append(&mut prompt.input);
        prompt.input = history;
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct DecoderRejected {
    info: Option<CodexErrorInfo>,
    pub(crate) message: &'static str,
}

impl DecoderRejected {
    pub(crate) fn allows_model_fallback(&self) -> bool {
        matches!(
            self.info,
            Some(CodexErrorInfo::ModelNotFound | CodexErrorInfo::ContextWindowExceeded)
        )
    }
}

impl From<ErrorEvent> for DecoderRejected {
    fn from(error: ErrorEvent) -> Self {
        let message = match error.codex_error_info {
            Some(CodexErrorInfo::ModelNotFound) => "summary model is unavailable",
            Some(CodexErrorInfo::ContextWindowExceeded) => {
                "summary input exceeds the context window"
            }
            _ => "summary request was not accepted",
        };
        Self {
            info: error.codex_error_info,
            message,
        }
    }
}

/// A lost owner cannot prove that its helper actor terminated; callers must not retry.
#[derive(Debug, thiserror::Error)]
#[error("decoder lifetime worker was lost before confirming cleanup: {0}")]
pub(crate) struct DecoderWorkerLost(tokio::task::JoinError);

pub(crate) struct DecoderRequest {
    pub(crate) config: Config,
    pub(crate) parent: Arc<Session>,
    pub(crate) turn: Arc<TurnContext>,
    pub(crate) source: Arc<SummarySource>,
    pub(crate) prompt: String,
    pub(crate) auth_owner: Option<AuthOwner>,
    pub(crate) cancellation: CancellationToken,
    pub(crate) deadline: Instant,
}

/// Returns `None` when the actor finishes successfully without display text.
pub(crate) async fn run(request: DecoderRequest) -> anyhow::Result<Option<String>> {
    run_with_startup(request, Arc::new(SessionStartup::default())).await
}

async fn run_with_startup(
    request: DecoderRequest,
    startup: Arc<SessionStartup>,
) -> anyhow::Result<Option<String>> {
    let cancellation = request.cancellation.child_token();
    // Dropping the caller cannot abandon partially acquired session resources.
    let _caller_guard = cancellation.clone().drop_guard();
    let originator = AuthStorageOriginator::from_client_name(&request.turn.originator);
    let worker = tokio::spawn(originator.scope(async move {
        let result = {
            let attempt =
                std::panic::AssertUnwindSafe(decode(&request, Arc::clone(&startup))).catch_unwind();
            tokio::pin!(attempt);
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(anyhow::anyhow!("decoder cancelled")),
                _ = tokio::time::sleep_until(request.deadline) => {
                    Err(anyhow::anyhow!("decoder startup/inference timed out"))
                }
                result = &mut attempt => result
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("decoder attempt panicked"))),
            }
        };
        // The initialization future is dropped before cleanup observes startup's resources.
        startup.cleanup().await;
        if let Some(io) = startup.io.get() {
            // Keep the session-loop termination barrier after durable cleanup.
            io.session_loop_termination.clone().await;
        }
        result
    }));
    worker.await.map_err(DecoderWorkerLost)?
}

fn decode(
    request: &DecoderRequest,
    startup: Arc<SessionStartup>,
) -> futures::future::BoxFuture<'_, anyhow::Result<Option<String>>> {
    // Erase the future at the recursive session-spawn boundary.
    Box::pin(async move {
        let parent = &request.parent;
        let turn = &request.turn;
        // Keep admission and partially acquired resources visible to the root's shutdown owner.
        startup.hold_membership(parent.services.local_agent_runtime.admit_start()?);
        let mut thread_extension_init = ExtensionDataInit::default();
        thread_extension_init.insert(SessionIsolation::Isolated);
        thread_extension_init.insert(CompactionDecoder {
            auth_owner: request.auth_owner.clone(),
            prefix_thread_id: matches!(request.source.as_ref(), SummarySource::Remote { .. })
                .then_some(parent.thread_id),
            source: Arc::clone(&request.source),
        });
        thread_extension_init.insert(ToolPolicy {
            allowed_tools: Some(Vec::new()),
            ..Default::default()
        });
        // Spell out this isolated boundary rather than expanding the ordinary delegate API with
        // decoder-specific switches. Shared services are capabilities; none select an environment
        // or contribute tools/instructions to this session.
        let (_session, io) = Session::spawn(SessionSpawnArgs {
            child_service_tier: None,
            attached_thread: false,
            startup: Some(startup),
            config: request.config.clone(),
            request_country: turn.request_country().clone(),
            prompt_cache_key: parent.services.model_client.prompt_cache_key_policy(),
            allow_provider_model_fallback: false,
            instructions: SessionInstructions::default(),
            installation_id: parent.installation_id.clone(),
            auth_manager: Arc::clone(&parent.services.auth_manager),
            runtime_auth: parent.services.runtime_auth.clone(),
            models_manager: parent.services.models_manager.clone(),
            git_root_discovery: Arc::clone(&parent.services.git_root_discovery),
            environment_manager: parent.services.turn_environments.environment_manager(),
            skills_service: Arc::clone(&parent.services.skills_service),
            plugins_manager: Arc::clone(&parent.services.plugins_manager),
            mcp_manager: Arc::clone(&parent.services.mcp_manager),
            network_proxy_hosting: parent.services.network_proxy_hosting,
            code_mode_session_provider: parent.services.code_mode_service.session_provider(),
            extensions: codex_extension_api::empty_extension_registry(),
            conversation_history: InitialHistory::New,
            create_preparation: None,
            resume_preparation: None,
            history_initialization: HistoryInitialization::New,
            disabled_plugin_ids: None,
            requested_history_mode: None,
            fork_persistence: ForkPersistence::Copied,
            session_source: SessionSource::SubAgent(SubAgentSource::Compact),
            forked_from_thread_id: None,
            parent_thread_id: Some(parent.thread_id),
            thread_source: Some(ThreadSource::Subagent),
            originator: turn.originator.clone(),
            agent_control: crate::agent::control::AgentControlInit::Provided {
                control: Arc::clone(&parent.services.agent_control),
                runtime: parent.services.local_agent_runtime.clone(),
            },
            dynamic_tools: Vec::new(),
            metrics_service_name: None,
            inherited_exec_policy: None,
            inherited_environments: Some(TurnEnvironmentSnapshot::default()),
            inherited_model_id_mapping: Some(Arc::clone(&parent.services.model_id_mapping)),
            parent_rollout_thread_trace: codex_rollout_trace::ThreadTraceContext::disabled(),
            user_shell_override: None,
            parent_trace: None,
            environment_requests: Vec::new(),
            thread_extension_init,
            turn_extension_init: Default::default(),
            client_mcp_extensions: Default::default(),
            reserved_thread_id: None,
            analytics_events_client: Some(parent.services.analytics_events_client.clone()),
            image_store: Arc::clone(&parent.services.image_store),
            thread_store: Arc::clone(&parent.services.thread_store),
            attestation_provider: parent.services.attestation_provider.clone(),
            external_time_provider: Some(Arc::clone(&parent.services.time_provider)),
            inherited_multi_agent_version: Some(MultiAgentVersion::Disabled),
            git_enrichment_policy: GitEnrichmentPolicy::Skip,
            windows_sandbox_proxy_settings_mode:
                codex_sandboxing::WindowsSandboxProxySettingsMode::Preserve,
        })
        .await?;
        // Put the task after the transcript, even if it ends in an unanswered request.
        // A generated message must not trigger user prompt hooks or resolve tool mentions.
        let task = match request.source.as_ref() {
            SummarySource::Remote { .. } => {
                ContextualUserFragment::into(DeveloperInstructions::new(&request.prompt))
            }
            SummarySource::Prepared(_) => ResponseInputItem::Message {
                role: "user".to_string(),
                content: vec![input_text(&request.prompt)],
                phase: None,
            }
            .into(),
        };
        let submission = io
            .submit_turn_input(
                TurnInputRequest::new(TurnInput::ResponseItem(task)).on_start(TurnStartOptions {
                    parent_turn_id: Some(turn.sub_id.clone()),
                    root_turn_id: turn.turn_metadata_state.root_turn_id(),
                    cyber_access_program: turn.cyber_access_program,
                    ..Default::default()
                }),
                TurnInputMode::StartIfIdle,
            )
            .await?;
        if !matches!(submission, TurnInputSubmission::Started { .. }) {
            anyhow::bail!("decoder turn input was not started: {submission:?}");
        }
        loop {
            match io.next_event().await?.msg {
                EventMsg::TurnComplete(completed) => {
                    if let Some(error) = completed.error {
                        return Err(DecoderRejected::from(error).into());
                    }
                    return Ok(completed.last_agent_message);
                }
                EventMsg::TurnAborted(aborted) => {
                    anyhow::bail!("decoder turn was aborted: {:?}", aborted.reason);
                }
                EventMsg::Error(error) if error.affects_turn_status() => {
                    return Err(DecoderRejected::from(error).into());
                }
                // Lifecycle/streaming events remain private to the decoder.
                _ => {}
            }
        }
    })
}

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod tests;

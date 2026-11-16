use crate::CodexThread;
use crate::TurnInputRequest;
use crate::TurnInputSubmission;
use crate::TurnStartOptions;
use crate::agent::AgentStatus;
use crate::agent::registry::AgentSubmission;
use crate::agent::response_observation::FinalResponseObservation;
use crate::agent::response_observation::ResponseObservationPolicy;
use crate::agent::role::DEFAULT_ROLE_NAME;
use crate::agent::role::resolve_role_config;
use crate::agent::types::AgentMetadata;
use crate::agent::types::LiveAgent;
use crate::agent_communication::AgentCommunicationContext;
use crate::config::Config;
use crate::config::RolloutBudgetConfig;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::thread_manager::ResumeThreadWithHistoryOptions;
use crate::thread_manager::ThreadIdGenerator;
use crate::thread_manager::ThreadManagerState;
use crate::thread_manager::default_thread_id_generator;
use crate::turn_timing::now_unix_timestamp_ms;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HasLegacyEvent;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::user_input::UserInput;
use codex_thread_store::ReadThreadParams;
use codex_user_input::ResolvedUserInput;
use futures::StreamExt;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use tracing::warn;
use uuid::Uuid;

pub(crate) use self::runtime::AgentControlInit;
pub(crate) use self::runtime::AgentTreeMembership;
pub(crate) use self::runtime::AgentTreeShutdownState;
pub(crate) use self::runtime::AgentTreeTeardownGuard;
pub(crate) use self::runtime::LocalAgentRuntime;
pub(in crate::agent) use spawn::effective_spawn_config;
pub(in crate::agent) use spawn::fresh_child_history_and_tools;
pub(in crate::agent) use spawn::inherited_dynamic_tools;
pub(in crate::agent) use spawn_guard::PendingHostSpawn;

mod aliases;
mod api;
mod attribution;
pub(crate) use crate::agent::types::AgentModelInputOrigin;
mod budget;
pub(crate) use aliases::AgentResumeOwnership;
mod close_response;
mod completion;
mod completion_watcher;
mod detach;
mod identity_snapshot;
pub(crate) use identity_snapshot::V1AgentIdentitySnapshot;
mod input;
mod mailbox_final_subscription;
mod mailbox_input;
mod mailbox_inventory;
pub(crate) use aliases::V1WaitStatusAuthority;
mod message_audit;
mod presentation;
mod presentation_ref;
mod response_delivery;
mod response_observer;
mod turn_queue;
mod wait_commentary;
pub(crate) use close_response::CloseAgentResponseDisposition;
pub(crate) use close_response::ClosedAgent;
pub(crate) use input::AgentControlInput;
pub(crate) use input::AgentInputTarget;
pub(crate) use turn_queue::QueuedInputObservationParams;
mod unified_input;
mod user_dispatch;
mod user_observation;
mod user_resume;
pub(crate) use user_resume::AgentAdoptionRequest;
mod user_spawn;
pub(in crate::agent) use presentation::ReplacedFinalResponseObservationBinding;
pub(crate) use user_dispatch::ResponseObservationSubmission;
pub(crate) use user_dispatch::ResumeUserInputAdmission;
mod restore_environments;
mod restore_metadata;
mod restore_publication;
mod restore_v2;
mod resume_delivery;
mod resume_registration;
pub(crate) use presentation::AgentTerminalPresentation;
pub(crate) use presentation::CompletionParentAdoption;
pub(crate) use presentation::CompletionParentBinding;
pub(crate) use presentation::CompletionParentState;
pub(crate) use presentation::CompletionPresentation;
pub(crate) use presentation::CompletionWatcherRegistration;
pub(crate) use presentation::PreparedRootCompletionAudit;
use presentation::ResponseObservationBinding;
use presentation::ResponseObservationBindingPublication;
pub(crate) use presentation::ResponseObservationDeliveryCommit;
pub(crate) use presentation::ResponseObservationDeliveryKind;
use presentation::ResponseObservationPersistence;
pub(crate) use presentation::RootCompletionAuditClaim;
pub(crate) use presentation::SessionPresentationId;
pub(crate) use presentation::TerminalPresentationDelivery;
pub(crate) use presentation::TerminalPresentationOutcome;
pub(crate) use presentation::WaitAgentPresentationCommit;
mod delivery;
mod directory;
#[cfg(test)]
pub(crate) use directory::AgentDirectoryEntry;
#[cfg(test)]
pub(crate) use directory::AgentDirectoryEntryStatus;
pub(crate) use directory::AgentDirectoryPage;
pub(crate) use directory::AgentDirectoryStatus;
mod execution;
pub(in crate::agent) mod fork_goal_context;
pub(in crate::agent) mod fork_notification_context;
mod guardian_root_evidence;
mod inspection;
mod interrupt;
mod legacy;
mod mailbox;
mod residency;
pub use residency::ThreadEvictionOutcome;
mod resume;
mod resume_model;
mod resume_role;
mod root_adoption;
mod root_handoff;
pub(crate) use root_handoff::guardian_mcp_handoff;
mod runtime;
mod runtime_context;
mod sender_context;
mod service_tier;
mod spawn;
mod spawn_guard;
mod spawn_ownership;
mod spawn_telemetry;
mod target;
mod user_authorization;
mod watch;

pub use guardian_root_evidence::GuardianRootEvidence;

/// Per-session controller handle for a local agent tree.
/// Handles retain a session identity and share their tree's `LocalAgentRuntime`.
/// Local startup preserves that state when creating or resuming children.
#[derive(Clone)]
pub(crate) struct LocalAgentControl {
    /// session_id is equal to the root thread's ID.
    session_id: SessionId,
    pub(crate) runtime: LocalAgentRuntime,
    session_id_is_bound: bool,
}

impl Default for LocalAgentControl {
    fn default() -> Self {
        Self::new(
            Weak::default(),
            default_thread_id_generator(),
            /*rollout_budget*/ None,
        )
    }
}

impl LocalAgentControl {
    pub(crate) fn response_observation_changed(&self) -> &tokio::sync::Notify {
        &self
            .runtime
            .wait_agent_presentations
            .response_observation_changed
    }

    /// Construct a new `LocalAgentControl` that can spawn/message agents via the given manager state.
    pub(crate) fn new(
        manager: Weak<ThreadManagerState>,
        thread_id_generator: ThreadIdGenerator,
        rollout_budget: Option<RolloutBudgetConfig>,
    ) -> Self {
        Self {
            session_id: SessionId::default(),
            runtime: LocalAgentRuntime::new(manager, thread_id_generator, rollout_budget),
            session_id_is_bound: false,
        }
    }

    pub(crate) fn with_session_id(mut self, session_id: SessionId, max_threads: usize) -> Self {
        self.session_id = session_id;
        self.runtime.agent_execution_limiter.initialize(max_threads);
        self.session_id_is_bound = true;
        self
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub(crate) fn bound_session_id(&self) -> Option<SessionId> {
        self.session_id_is_bound.then_some(self.session_id)
    }

    /// Send rich user input items to an existing agent thread.
    pub(crate) async fn send_input(
        &self,
        agent_id: ThreadId,
        input: Vec<ResolvedUserInput>,
        start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let submission = self.runtime.registry.mailbox_submission(agent_id);
        let thread = state.get_thread(agent_id).await?;
        self.submit_user_input(&state, &thread, &submission, input, start_options)
            .await
    }

    async fn submit_user_input(
        &self,
        state: &ThreadManagerState,
        thread: &Arc<CodexThread>,
        submission: &Arc<AgentSubmission>,
        input: Vec<ResolvedUserInput>,
        start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        let agent_id = thread.session.thread_id;
        let _submission_permit = Arc::clone(&submission.semaphore)
            .acquire_owned()
            .await
            .map_err(|err| {
                CodexErr::Fatal(format!("mailbox submission semaphore closed: {err}"))
            })?;
        let current_thread = state.get_thread(agent_id).await?;
        if !Arc::ptr_eq(thread, &current_thread)
            || !self
                .runtime
                .registry
                .submission_is_current(agent_id, submission)
        {
            return Err(CodexErr::ThreadNotFound(agent_id));
        }
        let last_task_message = non_empty_task_message(render_input_preview(&input));
        let result = match thread
            .start_or_steer_resolved_turn(
                TurnInputRequest::<ResolvedUserInput>::user_input(input).on_start(start_options),
            )
            .await
        {
            Ok(TurnInputSubmission::Started { turn_id, .. }) => Ok(turn_id),
            Ok(TurnInputSubmission::Accepted) => unreachable!("user input returns a turn outcome"),
            Ok(TurnInputSubmission::Steered { .. }) => {
                // MAv1 exposes an opaque `submission_id` to the model. The legacy
                // `Op::UserInput` path returned a fresh ID for every steer, while the
                // turn-input API returns the active turn ID. Keep the tool-visible ID
                // unique without adding a submission receipt back to Core.
                Ok(Uuid::now_v7().to_string())
            }
            Ok(TurnInputSubmission::NotSubmitted { reason }) => Err(CodexErr::InvalidRequest(
                format!("turn input was not submitted: {reason:?}"),
            )),
            Err(err) => Err(err),
        };
        let result = self
            .handle_thread_request_result(thread, state, result)
            .await;
        if result.is_ok() {
            self.runtime
                .registry
                .update_last_task_message(agent_id, submission, last_task_message);
        }
        result
    }

    pub(crate) async fn emit_sub_agent_activity(
        &self,
        thread_id: ThreadId,
        turn_id: String,
        item: SubAgentActivityItem,
    ) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(thread_id).await?;
        // Completion activity is best effort. A closing session may still be registered,
        // but only activity admitted before its completion drain can use its writer.
        let _admission = thread
            .session
            .submission_admission
            .try_accept_completion_delivery()
            .ok_or_else(|| {
                CodexErr::InvalidRequest("completion activity recipient is closing".into())
            })?;
        let started_at_ms = now_unix_timestamp_ms();
        let item = TurnItem::SubAgentActivity(item);
        thread
            .session
            .send_event_raw(Event {
                id: turn_id.clone(),
                msg: EventMsg::ItemStarted(ItemStartedEvent {
                    thread_id,
                    turn_id: turn_id.clone(),
                    item: item.clone(),
                    started_at_ms,
                }),
            })
            .await;
        let completed_at_ms = now_unix_timestamp_ms();
        let completed = ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: turn_id.clone(),
            item,
            started_at_ms: Some(started_at_ms),
            completed_at_ms,
        };
        thread
            .session
            .send_event_raw(Event {
                id: turn_id.clone(),
                msg: EventMsg::ItemCompleted(completed.clone()),
            })
            .await;
        for legacy in completed.as_legacy_events(/*show_raw_agent_reasoning*/ false) {
            thread
                .session
                .send_event_raw(Event {
                    id: turn_id.clone(),
                    msg: legacy,
                })
                .await;
        }
        Ok(())
    }

    /// Interrupt the current task for an existing agent thread.
    pub(crate) async fn interrupt_agent(&self, agent_id: ThreadId, op: Op) -> CodexResult<String> {
        self.interrupt_agent_with_runtime(agent_id, op)
            .await
            .map(|(submission_id, _runtime)| submission_id)
    }

    pub(crate) async fn interrupt_agent_with_runtime(
        &self,
        agent_id: ThreadId,
        op: Op,
    ) -> CodexResult<(String, crate::agent::UserAgentRuntime)> {
        let state = self.runtime.upgrade()?;
        // A stopped runtime still needs exact-instance cleanup. The live-only
        // admission helper would return NotFound before that cleanup can run.
        let _lifecycle = state.agent_lifecycle_lock(agent_id).lock_owned().await;
        let thread = state.get_thread(agent_id).await?;
        if thread.session_source().is_internal() || thread.session.session_id() != self.session_id()
        {
            return Err(CodexErr::ThreadNotFound(agent_id));
        }
        state.check_restoration_fence(agent_id)?;
        self.require_current_agent_ownership(agent_id).await?;
        let submission_id = self.interrupt_thread(&thread, op).await?;
        Ok((
            submission_id,
            crate::agent::UserAgentRuntime::capture(&thread),
        ))
    }

    pub(crate) async fn interrupt_thread(
        &self,
        thread: &Arc<CodexThread>,
        op: Op,
    ) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        thread.ensure_not_unloading()?;
        let result = if thread.is_running() {
            thread.session.submission_admission.check_ready()?;
            state
                .send_pinned_op(
                    thread, op, /*parent_turn_id*/ None, /*root_turn_id*/ None,
                    /*residency_guard*/ None, /*message_delivery*/ None,
                )
                .await
        } else {
            Err(CodexErr::InternalAgentDied)
        };
        self.handle_thread_request_result(thread, &state, result)
            .await
    }

    async fn handle_thread_request_result<T>(
        &self,
        thread: &Arc<CodexThread>,
        state: &ThreadManagerState,
        result: CodexResult<T>,
    ) -> CodexResult<T> {
        let agent_id = thread.session.thread_id;
        if result
            .as_ref()
            .is_err_and(|err| matches!(err.details(), CodexErrorDetails::InternalAgentDied))
            && state
                .remove_thread_if_matches(&agent_id, thread)
                .await
                .is_some()
        {
            let threads = state.threads.read().await;
            if threads.get(&agent_id).is_none_or(|thread| {
                !Arc::ptr_eq(
                    &self.runtime.registry,
                    &thread.session.services.local_agent_runtime.registry,
                )
            }) {
                self.runtime.forget_v2_residency(agent_id);
                self.runtime.registry.release_spawned_thread(agent_id);
            }
        }
        result
    }

    /// Fetch the last known status for `agent_id`, returning `NotFound` when unavailable.
    pub(crate) async fn get_status(&self, agent_id: ThreadId) -> AgentStatus {
        let Ok(state) = self.runtime.upgrade() else {
            // No agent available if upgrade fails.
            return AgentStatus::NotFound;
        };
        let Ok(thread) = state.get_thread(agent_id).await else {
            return self
                .runtime
                .registry
                .evicted_status(agent_id)
                .unwrap_or(AgentStatus::NotFound);
        };
        thread.agent_status().await
    }

    pub(crate) fn get_agent_metadata(&self, agent_id: ThreadId) -> Option<AgentMetadata> {
        self.runtime.registry.agent_metadata_for_thread(agent_id)
    }

    pub(crate) async fn list_agents(
        &self,
        current_session_source: &SessionSource,
        path_prefix: Option<&str>,
    ) -> CodexResult<Vec<LiveAgent>> {
        let state = self.runtime.upgrade()?;
        let resolved_prefix = path_prefix
            .map(|prefix| {
                current_session_source
                    .get_agent_path()
                    .unwrap_or_else(AgentPath::root)
                    .resolve(prefix)
                    .map_err(CodexErr::UnsupportedOperation)
            })
            .transpose()?;

        let mut live_agents = self.runtime.registry.live_agents();
        live_agents.sort_by(|left, right| {
            left.agent_path
                .as_deref()
                .unwrap_or_default()
                .cmp(right.agent_path.as_deref().unwrap_or_default())
                .then_with(|| {
                    left.agent_id
                        .map(|id| id.to_string())
                        .unwrap_or_default()
                        .cmp(&right.agent_id.map(|id| id.to_string()).unwrap_or_default())
                })
        });

        let root_path = AgentPath::root();
        let mut agents = Vec::with_capacity(live_agents.len().saturating_add(1));
        if resolved_prefix
            .as_ref()
            .is_none_or(|prefix| agent_matches_prefix(Some(&root_path), prefix))
            && let Some(root_thread_id) = self.runtime.registry.agent_id_for_path(&root_path)
            && let Ok(root_thread) = state.get_thread(root_thread_id).await
        {
            agents.push(LiveAgent {
                thread_id: root_thread_id,
                metadata: AgentMetadata {
                    agent_id: Some(root_thread_id),
                    agent_path: Some(root_path),
                    ..Default::default()
                },
                status: root_thread.agent_status().await,
            });
        }

        for metadata in live_agents {
            let Some(thread_id) = metadata.agent_id else {
                continue;
            };
            if resolved_prefix
                .as_ref()
                .is_some_and(|prefix| !agent_matches_prefix(metadata.agent_path.as_ref(), prefix))
            {
                continue;
            }

            let status = match state.get_thread(thread_id).await {
                Ok(thread) => thread.agent_status().await,
                Err(_) => match self.runtime.registry.evicted_status(thread_id) {
                    Some(status) => status,
                    None => continue,
                },
            };
            agents.push(LiveAgent {
                thread_id,
                metadata,
                status,
            });
        }

        Ok(agents)
    }

    fn prepare_agent_metadata(
        &self,
        reservation: &mut crate::agent::registry::SpawnReservation,
        config: &Config,
        agent_path: Option<AgentPath>,
        agent_role: Option<String>,
        preferred_agent_nickname: Option<String>,
    ) -> CodexResult<AgentMetadata> {
        if let Some(agent_path) = agent_path.as_ref() {
            reservation.reserve_agent_path(agent_path)?;
        }
        let candidate_names = spawn::agent_nickname_candidates(config, agent_role.as_deref());
        let candidate_name_refs: Vec<&str> = candidate_names.iter().map(String::as_str).collect();
        let agent_nickname = Some(reservation.reserve_agent_nickname_with_preference(
            &candidate_name_refs,
            preferred_agent_nickname.as_deref(),
        )?);
        Ok(AgentMetadata {
            agent_id: None,
            agent_path,
            agent_nickname,
            agent_role,
            last_task_message: None,
        })
    }

    fn prepare_restored_agent_metadata_exact(
        &self,
        reservation: &mut crate::agent::registry::SpawnReservation,
        agent_path: Option<AgentPath>,
        agent_role: Option<String>,
        agent_nickname: Option<String>,
    ) -> CodexResult<AgentMetadata> {
        if let Some(path) = &agent_path {
            reservation.reserve_agent_path(path)?;
        }
        if let Some(nickname) = agent_nickname.as_deref() {
            reservation.reserve_agent_nickname_with_preference(&[], Some(nickname))?;
        }
        Ok(AgentMetadata {
            agent_path,
            agent_role,
            agent_nickname,
            ..Default::default()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_thread_spawn(
        &self,
        reservation: &mut crate::agent::registry::SpawnReservation,
        config: &Config,
        parent_thread_id: ThreadId,
        depth: i32,
        agent_path: Option<AgentPath>,
        agent_role: Option<String>,
        preferred_agent_nickname: Option<String>,
    ) -> CodexResult<(SessionSource, AgentMetadata)> {
        if depth == 1 {
            self.runtime.registry.register_root_thread(parent_thread_id);
        }
        let agent_metadata = self.prepare_agent_metadata(
            reservation,
            config,
            agent_path,
            agent_role,
            preferred_agent_nickname,
        )?;
        let session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth,
            agent_path: agent_metadata.agent_path.clone(),
            agent_nickname: agent_metadata.agent_nickname.clone(),
            agent_role: agent_metadata.agent_role.clone(),
        });
        Ok((session_source, agent_metadata))
    }

    async fn inherited_environments_for_source(
        &self,
        state: &Arc<ThreadManagerState>,
        session_source: Option<&SessionSource>,
    ) -> Option<TurnEnvironmentSnapshot> {
        let parent_thread_id = session_source?.parent_thread_id()?;
        let parent_thread = state.get_thread(parent_thread_id).await.ok()?;
        Some(parent_thread.session.inherited_environment_snapshot().await)
    }

    async fn inherited_exec_policy_for_source(
        &self,
        state: &Arc<ThreadManagerState>,
        session_source: Option<&SessionSource>,
        child_config: &Config,
    ) -> Option<Arc<crate::exec_policy::ExecPolicyManager>> {
        inherited_exec_policy_for_source(state, session_source, child_config).await
    }
}

async fn inherited_exec_policy_for_source(
    state: &ThreadManagerState,
    session_source: Option<&SessionSource>,
    child_config: &Config,
) -> Option<Arc<crate::exec_policy::ExecPolicyManager>> {
    let parent_thread_id = session_source?.parent_thread_id()?;
    let parent_thread = state.get_thread(parent_thread_id).await.ok()?;
    inherited_exec_policy_for_parent(&parent_thread, child_config).await
}

pub(in crate::agent) async fn inherited_exec_policy_for_parent(
    parent_thread: &crate::CodexThread,
    child_config: &Config,
) -> Option<Arc<crate::exec_policy::ExecPolicyManager>> {
    let parent_config = parent_thread.session.get_config().await;
    if !crate::exec_policy::child_uses_parent_exec_policy(&parent_config, child_config) {
        return None;
    }

    Some(Arc::clone(&parent_thread.session.services.exec_policy))
}

fn agent_matches_prefix(agent_path: Option<&AgentPath>, prefix: &AgentPath) -> bool {
    if prefix.is_root() {
        return true;
    }

    agent_path.is_some_and(|agent_path| {
        agent_path == prefix
            || agent_path
                .as_str()
                .strip_prefix(prefix.as_str())
                .is_some_and(|suffix| suffix.starts_with('/'))
    })
}

pub(crate) fn render_input_preview(input: &[ResolvedUserInput]) -> String {
    input
        .iter()
        .map(|item| match item {
            ResolvedUserInput::Text { text, .. } => text.clone(),
            ResolvedUserInput::Image { .. } => "[image]".to_string(),
            ResolvedUserInput::LocalImage { path, .. } => {
                format!("[local_image:{}]", path.display())
            }
            ResolvedUserInput::Audio { .. } => "[audio]".to_string(),
            ResolvedUserInput::LocalAudio { path, .. } => {
                format!("[local_audio:{}]", path.display())
            }
            ResolvedUserInput::Skill { name, path, .. } => {
                format!("[skill:${name}]({})", path.display())
            }
            ResolvedUserInput::Mention { name, path, .. } => format!("[mention:${name}]({path})"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn non_empty_task_message(message: String) -> Option<String> {
    (!message.is_empty()).then_some(message)
}

pub(crate) fn render_client_input_preview(input: &[UserInput]) -> String {
    input
        .iter()
        .map(|item| match item {
            UserInput::Text { text, .. } => text.clone(),
            UserInput::Image { .. } => "[image]".to_string(),
            UserInput::LocalImage { path, .. } => format!("[local_image:{}]", path.display()),
            UserInput::Audio { .. } => "[audio]".to_string(),
            UserInput::LocalAudio { path } => format!("[local_audio:{}]", path.display()),
            UserInput::Skill { name, path } => format!("[skill:${name}]({})", path.display()),
            UserInput::Mention { name, path } => format!("[mention:${name}]({path})"),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn thread_spawn_depth(session_source: &SessionSource) -> Option<i32> {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { depth, .. }) => Some(*depth),
        _ => None,
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;

use super::delivery::CapturedRecipient;
use super::residency::is_v2_resident_session_source;
use super::resume_role::apply_resumed_agent_role;
use super::spawn_guard::PendingSpawn;
use super::spawn_ownership::PreparedAgentSpawn;
use super::spawn_telemetry::SpawnMeasurements;
use super::spawn_telemetry::record_spawn_success;
use super::*;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::helper_daybreak;
use crate::agent::history::load_agent_model_context;
use crate::agent::history::prepare_forked_history;
use crate::agent::types::AgentMetadata;
use crate::agent::types::LiveAgent;
use crate::agent::types::SpawnAgentOptions;
use crate::agent::types::SpawnProgramSource;
use crate::agents_md_manager::SessionInstructions;
use crate::codex_thread::CodexThread;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::PermissionProfileSnapshot;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::combine_selected_capability_roots;
use crate::thread_manager::StartThreadOptions;
use codex_features::Feature;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::error::AgentErrorContext;
use codex_protocol::intersect_effective_permission_profiles;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_utils_path_uri::PathUri;
use futures::stream;
use std::time::Instant;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

const AGENT_NAMES: &str = include_str!("../../../assets/agent/agent_names.txt");

/// Initial input delivered after a spawned agent acquires execution capacity.
///
/// V2 communication spawns keep the communication and its context paired so centralized
/// submission and lifecycle logging cannot receive one without the other. Other spawn sources
/// provide user input directly, making an uncontextualized inter-agent communication
/// unrepresentable.
#[allow(clippy::large_enum_variant)]
pub(super) enum SpawnInitialInput {
    UserInput(Vec<ResolvedUserInput>),
    ModelInput {
        input: Vec<ResolvedUserInput>,
        origin: AgentModelInputOrigin,
    },
    UserControlled {
        input: Option<Vec<UserInput>>,
        task_preview: Option<String>,
    },
    InterAgentCommunication(InterAgentCommunication, AgentCommunicationContext),
}

pub(in crate::agent) async fn effective_spawn_config(
    thread: &CodexThread,
) -> CodexResult<ThreadConfigSnapshot> {
    let mut config = thread.config_snapshot().await;
    let model_info = thread
        .thread_extension_data()
        .get::<codex_protocol::openai_models::ModelInfo>()
        .ok_or_else(|| CodexErr::Fatal("spawned thread is missing model metadata".to_string()))?;
    config.reasoning_effort = config
        .reasoning_effort
        .or_else(|| model_info.default_reasoning_level.clone())
        .map(|effort| model_info.resolve_reasoning_effort(effort));
    Ok(config)
}

pub(super) struct SpawnedAgent {
    pub(super) runtime: crate::agent::UserAgentRuntime,
    pub(super) agent: LiveAgent,
    pub(super) config: ThreadConfigSnapshot,
    pub(super) alias: Option<codex_agent_graph_store::AgentAlias>,
    pub(super) post_admission_warning: Option<String>,
    pub(super) input_outcome: Option<crate::agent::UserAgentInputOutcome>,
}

fn default_agent_nickname_list() -> Vec<&'static str> {
    AGENT_NAMES
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

pub(super) fn agent_nickname_candidates(config: &Config, role_name: Option<&str>) -> Vec<String> {
    let role_name = role_name.unwrap_or(DEFAULT_ROLE_NAME);
    if let Some(candidates) =
        resolve_role_config(config, role_name).and_then(|role| role.nickname_candidates.clone())
    {
        return candidates;
    }

    default_agent_nickname_list()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

pub(in crate::agent) async fn fresh_child_history_and_tools(
    parent: &CodexThread,
    config: &Config,
    version: MultiAgentVersion,
) -> (Option<ThreadHistoryMode>, Vec<DynamicToolSpec>) {
    // Legacy is explicit too; None now defaults to Paginated.
    let history_mode = Some(parent.config_snapshot().await.history_mode);
    (
        history_mode,
        inherited_dynamic_tools(parent, config, version).await,
    )
}

pub(in crate::agent) async fn inherited_dynamic_tools(
    parent: &CodexThread,
    config: &Config,
    version: MultiAgentVersion,
) -> Vec<DynamicToolSpec> {
    if version.uses_v2_runtime() && config.features.enabled(Feature::MultiAgentV2DynamicTools) {
        parent.session.dynamic_tools().await.to_vec()
    } else {
        Vec::new()
    }
}

impl LocalAgentControl {
    pub(super) async fn restore_agent_identities(
        &self,
        config: &Config,
        state: &ThreadManagerState,
        descendant_ids: Vec<ThreadId>,
    ) {
        let registry = &self.runtime.registry;
        // Overlap storage reads, but reserve paths and nicknames in graph order.
        let mut stored_threads = stream::iter(
            descendant_ids
                .into_iter()
                .filter(|thread_id| registry.agent_metadata_for_thread(*thread_id).is_none())
                .map(|thread_id| async move {
                    let stored_thread = state
                        .read_stored_thread(ReadThreadParams {
                            thread_id,
                            include_archived: true,
                            include_history: false,
                        })
                        .await;
                    (thread_id, stored_thread)
                }),
        )
        .buffered(/*n*/ 8);

        while let Some((thread_id, stored_thread)) = stored_threads.next().await {
            if registry.agent_metadata_for_thread(thread_id).is_some() {
                continue;
            }
            let restore_result = stored_thread.and_then(|stored_thread| {
                let stored_agent_path = stored_thread
                    .agent_path
                    .as_deref()
                    .map(AgentPath::try_from)
                    .transpose()
                    .map_err(|err| {
                        CodexErr::InvalidRequest(format!("invalid stored agent path: {err}"))
                    })?;
                let mut reservation = registry.reserve_spawn_slot(/*max_threads*/ None)?;
                let mut metadata = self.prepare_agent_metadata(
                    &mut reservation,
                    config,
                    stored_agent_path.or_else(|| stored_thread.source.get_agent_path()),
                    stored_thread
                        .agent_role
                        .or_else(|| stored_thread.source.get_agent_role()),
                    stored_thread
                        .agent_nickname
                        .or_else(|| stored_thread.source.get_nickname()),
                )?;
                metadata.agent_id = Some(thread_id);
                reservation.commit(metadata);
                Ok(())
            });
            if let Err(err) = restore_result {
                warn!("failed to restore V2 agent metadata for {thread_id}: {err}");
            }
        }
    }

    /// Model authorship is an internal capability, not part of the public spawn options.
    pub(crate) async fn spawn_model_agent_with_metadata(
        &self,
        config: Config,
        input: Vec<ResolvedUserInput>,
        session_source: Option<SessionSource>,
        options: SpawnAgentOptions,
        origin: AgentModelInputOrigin,
    ) -> CodexResult<(LiveAgent, ThreadConfigSnapshot)> {
        Box::pin(self.spawn_agent_internal(
            config,
            SpawnInitialInput::ModelInput { input, origin },
            session_source,
            options,
        ))
        .await
    }

    /// Spawn a new agent thread and submit the initial prompt.
    #[cfg(test)]
    pub(crate) async fn spawn_agent(
        &self,
        config: Config,
        initial_input: Vec<ResolvedUserInput>,
        session_source: Option<SessionSource>,
    ) -> CodexResult<ThreadId> {
        let (spawned_agent, _) = Box::pin(self.spawn_agent_internal(
            config,
            SpawnInitialInput::UserInput(initial_input),
            session_source,
            SpawnAgentOptions::default(),
        ))
        .await?;
        Ok(spawned_agent.thread_id)
    }

    fn validate_loaded_v3_child(
        &self,
        thread: &CodexThread,
        parent_thread_id: ThreadId,
    ) -> CodexResult<()> {
        if thread.is_running()
            && thread.multi_agent_version() == Some(MultiAgentVersion::V3)
            && thread.session_source.parent_thread_id() == Some(parent_thread_id)
            && Arc::ptr_eq(
                &self.runtime.registry,
                &thread.session.services.local_agent_runtime.registry,
            )
        {
            return Ok(());
        }
        Err(CodexErr::InvalidRequest(format!(
            "multi-agent v2 child {} is not owned by its loaded parent",
            thread.session.thread_id
        )))
    }

    /// Reload under the provided parent or recover it for a cold, environment-restricted child.
    /// Keep the returned residency pin until the caller has submitted its input.
    pub(crate) fn ensure_v3_agent_loaded(
        &self,
        config: Config,
        thread_id: ThreadId,
        parent: Option<Arc<CodexThread>>,
    ) -> futures::future::BoxFuture<'_, CodexResult<Option<tokio::sync::OwnedRwLockReadGuard<()>>>>
    {
        Box::pin(async move {
            let membership = self.runtime.admit_start()?;
            let control = self.clone();
            tokio::spawn(async move {
                control
                    .ensure_v3_agent_loaded_serialized(config, thread_id, parent, membership)
                    .await
            })
            .await
            .map_err(|error| CodexErr::Fatal(format!("agent restoration worker failed: {error}")))?
        })
    }

    async fn ensure_v3_agent_loaded_serialized(
        &self,
        mut config: Config,
        thread_id: ThreadId,
        parent: Option<Arc<CodexThread>>,
        membership: AgentTreeMembership,
    ) -> CodexResult<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        let state = self.runtime.upgrade()?;
        let lifecycle = state.agent_lifecycle_lock(thread_id).lock_owned().await;
        state.ensure_membership_mutation_allowed(thread_id).await?;
        state.check_restoration_fence(thread_id)?;
        if let Some(alias) = self.current_agent_alias(thread_id).await?
            && (Some(alias.session_id) != self.bound_session_id()
                || alias.state != codex_agent_graph_store::AgentAliasState::Active)
        {
            return Err(CodexErr::InvalidRequest(format!(
                "agent {thread_id} no longer belongs to this open V3 tree"
            )));
        }
        if parent.is_none()
            && let Ok(thread) = state.get_thread(thread_id).await
        {
            if !thread.is_running()
                || !self
                    .runtime
                    .shares_tree_with(&thread.session.services.local_agent_runtime)
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "agent {thread_id} is unavailable in this V3 tree"
                )));
            }
            return self.runtime.pin_v2_residency(&thread).await;
        }
        let registered_metadata = self
            .runtime
            .registry
            .agent_metadata_for_thread(thread_id)
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        let registered_parent_thread_id = registered_metadata
            .agent_path
            .as_ref()
            .and_then(|agent_path| agent_path.as_str().rsplit_once('/'))
            .and_then(|(parent_path, _)| AgentPath::try_from(parent_path).ok())
            .and_then(|parent_path| self.runtime.registry.agent_id_for_path(&parent_path));
        let evicted_environments = self.runtime.registry.evicted_environments(thread_id);
        if parent.is_none() {
            // The caller may be a sibling with a different environment grant.
            config.spawn_environment_ids = None;
            if let Some(evicted) = &evicted_environments {
                // Preserve the worker's permissions while keeping the current wake configuration.
                config.spawn_environment_ids = evicted.config.spawn_environment_ids.clone();
                config.permissions = evicted.config.permissions.clone();
                config.approvals_reviewer = evicted.config.approvals_reviewer;
                config.requested_approvals_reviewer = evicted.config.requested_approvals_reviewer;
            }
        }
        let mut environment_selections = evicted_environments
            .as_ref()
            .map(|environments| environments.selections.clone());
        let independent_service_tier = evicted_environments
            .as_ref()
            .filter(|evicted| evicted.has_independent_service_tier)
            .map(|evicted| evicted.config.service_tier.clone());
        let evicted_environments = evicted_environments.map(|environments| environments.bindings);

        let stored_thread = state
            .read_stored_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        let stored_model = stored_thread.model.clone();
        let stored_model_provider = stored_thread.model_provider.clone();
        let stored_reasoning_effort = stored_thread.reasoning_effort.clone();
        let stored_source = stored_thread.source.clone();
        let stored_parent_thread_id = stored_thread.parent_thread_id;
        let history =
            load_agent_model_context(&state, thread_id, stored_thread.history_mode).await?;
        let initial_history = InitialHistory::Resumed(ResumedHistory {
            history_revision: history.revision,
            conversation_id: thread_id,
            history: Arc::new(history.items),
            rollout_path: stored_thread.rollout_path,
        });
        if initial_history.get_multi_agent_version() != Some(MultiAgentVersion::V3) {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let resumed_session_source = initial_history
            .get_resumed_session_sources()
            .map(|(session_source, _)| session_source)
            .unwrap_or_else(|| stored_source.clone());
        let session_source = if stored_source.is_non_root_agent() {
            stored_source
        } else if let (Some(parent_thread_id), Some(agent_path)) = (
            registered_parent_thread_id,
            registered_metadata.agent_path.clone(),
        ) {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: i32::try_from(agent_path.as_str().matches('/').count().saturating_sub(1))
                    .unwrap_or(i32::MAX),
                agent_path: Some(agent_path),
                agent_nickname: registered_metadata.agent_nickname.clone(),
                agent_role: registered_metadata.agent_role.clone(),
            })
        } else {
            resumed_session_source
        };
        // A follow-up can come from a sibling or skip an unloaded parent.
        // Restore the actual owner before applying the child's saved environment limit.
        let parent = if parent.is_none()
            && evicted_environments.is_none()
            && initial_history.resumed_spawn_environment_ids().is_some()
        {
            let parent_id = session_source.parent_thread_id().ok_or_else(|| {
                CodexErr::InvalidRequest(format!("missing parent for restricted child {thread_id}"))
            })?;
            if let Ok(owner) = state.get_thread(parent_id).await {
                Some(owner)
            } else {
                // Subtree handoff locks ancestors first. Restore the missing parent
                // outside the child gate, then revalidate ownership and history.
                let root_id = self
                    .runtime
                    .registry
                    .agent_id_for_path(&AgentPath::root())
                    .ok_or(CodexErr::ThreadNotFound(parent_id))?;
                let root = state.get_thread(root_id).await?;
                drop(lifecycle);
                let owner = self.load_suspended_child(&root, parent_id).await?.thread;
                return Box::pin(self.ensure_v3_agent_loaded_serialized(
                    config,
                    thread_id,
                    Some(owner),
                    membership,
                ))
                .await;
            }
        } else {
            parent
        };
        let owner_thread_id = parent.as_ref().map(|parent| parent.session.thread_id);
        if let Some(parent) = &parent {
            let parent_thread_id = parent.session.thread_id;
            let registered_parent = state.get_thread(parent_thread_id).await.ok();
            if !registered_parent
                .as_ref()
                .is_some_and(|registered| Arc::ptr_eq(registered, parent))
                || !parent.is_running()
                || parent.multi_agent_version() != Some(MultiAgentVersion::V3)
                || !Arc::ptr_eq(
                    &self.runtime.registry,
                    &parent.session.services.local_agent_runtime.registry,
                )
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "cannot resume multi-agent v2 child {thread_id}: parent ownership is unavailable; resume the parent first"
                )));
            }
            if session_source.parent_thread_id() != Some(parent_thread_id)
                || initial_history
                    .get_resumed_parent_thread_id()
                    .is_some_and(|recorded_parent| recorded_parent != parent_thread_id)
                || stored_parent_thread_id
                    .is_some_and(|recorded_parent| recorded_parent != parent_thread_id)
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "cannot resume multi-agent v2 child {thread_id}: recorded parent ownership is inconsistent"
                )));
            }
            if let Ok(thread) = state.get_thread(thread_id).await {
                self.validate_loaded_v3_child(&thread, parent_thread_id)?;
                return self.runtime.pin_v2_residency(&thread).await;
            }
        }
        let parent = if let Some(parent) = parent {
            let turn = parent
                .session
                .new_turn_with_default_settings(Uuid::now_v7().to_string(), Default::default())
                .await;
            config = build_agent_resume_config(&turn).map_err(|_| {
                CodexErr::InvalidRequest(format!(
                    "cannot resume multi-agent v2 child {thread_id} with the current parent settings"
                ))
            })?;
            let environments = parent.session.inherited_environment_snapshot().await;
            Some((parent, environments))
        } else {
            None
        };
        config.model_reasoning_effort = stored_reasoning_effort;
        if let Some(role_name) = session_source.get_agent_role() {
            apply_resumed_agent_role(&mut config, &role_name).await?;
        }
        config.service_tier = independent_service_tier.unwrap_or_else(|| self.root_service_tier());
        if let Some(model) = stored_model {
            config.model = Some(model);
        }
        if config.model_provider_id != stored_model_provider {
            config.model_provider = config
                .model_providers
                .get(&stored_model_provider)
                .cloned()
                .ok_or_else(|| {
                    CodexErr::InvalidRequest(format!(
                        "Model provider `{stored_model_provider}` not found"
                    ))
                })?;
            config.model_provider_id = stored_model_provider;
        }
        let parent_thread_id = owner_thread_id
            .or_else(|| initial_history.get_resumed_parent_thread_id())
            .or(stored_parent_thread_id)
            .or(registered_parent_thread_id)
            .or_else(|| session_source.parent_thread_id());
        let (inherited_environments, inherited_exec_policy, client_mcp_extensions) = if let Some(
            (parent, parent_environments),
        ) =
            parent.as_ref()
        {
            let parent_config = parent.session.get_config().await;
            if !crate::exec_policy::child_uses_parent_exec_policy(&parent_config, &config) {
                return Err(CodexErr::InvalidRequest(format!(
                    "cannot resume multi-agent v2 child {thread_id}: parent execution policy has changed; retry through the parent"
                )));
            }
            if let Some(selections) = environment_selections.as_mut() {
                let parent_selections = parent_environments.all_selections();
                let ready_parent = parent_environments.refresh_readiness();
                let ready_evicted = evicted_environments
                    .as_ref()
                    .map(TurnEnvironmentSnapshot::refresh_readiness);
                for selection in selections {
                    let environment_id = &selection.environment_id;
                    let invalid_environment = |reason: &str| {
                        CodexErr::InvalidRequest(format!(
                            "cannot resume multi-agent v2 child {thread_id}: cached environment {environment_id} {reason}"
                        ))
                    };
                    // A changed parent selection does not revoke the child's retained binding.
                    // If the parent still configures this workspace, keep enforcing its current
                    // roots and permissions rather than restoring superseded authority.
                    let owner_environments = if parent_selections.iter().any(|parent_selection| {
                        parent_selection.environment_id == selection.environment_id
                            && parent_selection.cwd == selection.cwd
                    }) {
                        &ready_parent
                    } else {
                        ready_evicted.as_ref().unwrap_or(&ready_parent)
                    };
                    let owner_environment = owner_environments
                        .turn_environments()
                        .find(|environment| environment.selection.has_same_workspace(selection))
                        .ok_or_else(|| {
                            invalid_environment("has no matching ready environment binding")
                        })?;
                    let owner_config = owner_environment.config();
                    let child_config = match &selection.config {
                        EnvironmentConfigState::FromThread => {
                            // Pin current owner authority instead of re-inferring child settings.
                            selection.config = EnvironmentConfigState::Ready(owner_config.clone());
                            continue;
                        }
                        EnvironmentConfigState::Ready(config) => config,
                        EnvironmentConfigState::Pending | EnvironmentConfigState::Failed(_) => {
                            return Err(invalid_environment("configuration is not ready"));
                        }
                    };
                    let mut bounded_config = child_config.clone();
                    bounded_config.permission_profile = owner_config.permission_profile.clone();
                    if bounded_config != *owner_config {
                        return Err(invalid_environment(
                            "configuration differs from the current parent",
                        ));
                    }
                    if child_config.permission_profile == owner_config.permission_profile {
                        continue;
                    }
                    if owner_environment.environment().is_remote() {
                        return Err(invalid_environment(
                            "permissions changed on a remote executor",
                        ));
                    }
                    let cwd = selection.cwd.to_abs_path().map_err(|_| {
                        invalid_environment("working directory is not a local absolute path")
                    })?;
                    let roots = owner_environment
                        .workspace_roots()
                        .iter()
                        .map(PathUri::to_abs_path)
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|_| {
                            invalid_environment("workspace roots are not local absolute paths")
                        })?;
                    let authority = owner_environment
                        .permission_profile()
                        .clone()
                        .materialize_project_roots_with_workspace_roots(&roots);
                    let requested = child_config
                        .permission_profile
                        .permission_profile()
                        .clone()
                        .materialize_project_roots_with_workspace_roots(&roots);
                    let permissions =
                        intersect_effective_permission_profiles(&authority, &requested, &cwd)
                            .map_err(|err| {
                                invalid_environment(&format!(
                                    "permissions cannot be intersected safely: {err}"
                                ))
                            })?;
                    bounded_config.permission_profile =
                        PermissionProfileSnapshot::legacy(permissions);
                    selection.config = EnvironmentConfigState::Ready(bounded_config);
                }
            }
            (
                Some(
                    evicted_environments
                        .as_ref()
                        .unwrap_or(parent_environments)
                        .clone(),
                ),
                Some(Arc::clone(&parent.session.services.exec_policy)),
                Some(parent.client_mcp_extensions()),
            )
        } else {
            (
                match &evicted_environments {
                    Some(environments) => Some(environments.clone()),
                    None => {
                        self.inherited_environments_for_source(&state, Some(&session_source))
                            .await
                    }
                },
                inherited_exec_policy_for_source(&state, Some(&session_source), &config).await,
                None,
            )
        };
        let inherited_parent = if let Some((parent, _)) = parent.as_ref() {
            Some(Arc::clone(parent))
        } else if let Some(parent_thread_id) = parent_thread_id {
            state.get_thread(parent_thread_id).await.ok()
        } else {
            None
        };
        let request_country = if let Some(parent) = &inherited_parent {
            parent.config_snapshot().await.request_country
        } else {
            codex_protocol::RequestCountry::UNKNOWN
        };
        let prompt_cache_key = inherited_parent.as_ref().map(|parent| {
            parent
                .session
                .services
                .model_client
                .prompt_cache_key_policy()
        });
        let inherited_instructions = if let Some(parent) = inherited_parent {
            Some(parent.session.inherited_instructions().await)
        } else {
            self.runtime
                .shared_thread_instructions_provider
                .get()
                .map(|provider| SessionInstructions {
                    thread_provider: Some(Arc::clone(provider)),
                    ..Default::default()
                })
        };
        let subagent_analytics =
            if let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) = &session_source
                && let Some(parent_thread_id) = parent_thread_id
                && let Ok(parent) = state.get_thread(parent_thread_id).await
            {
                Some(parent.session.app_server_client_metadata().await)
            } else {
                None
            };
        // Reserving a slot can evict an idle nested parent. Capture its instructions and
        // analytics metadata alongside its authority before the live parent can disappear.
        let residency_slot = self
            .reserve_v2_residency_slot(&state, &config, &membership, thread_id)
            .await?;

        let notification_source = session_source.clone();
        match state
            .resume_thread_with_history_with_source(ResumeThreadWithHistoryOptions {
                registration: crate::thread_manager::ThreadRegistrationMode::Immediate,
                ownership_override: None,
                config,
                request_country,
                prompt_cache_key,
                initial_history,
                agent_control: self.clone(),
                session_source,
                parent_thread_id,
                environment_selections,
                inherited_environments,
                inherited_instructions,
                inherited_exec_policy,
                required_session_id: None,
                client_mcp_extensions_override: client_mcp_extensions,
            })
            .await
        {
            Ok(reloaded_thread) => {
                if let Some(parent_thread_id) = owner_thread_id {
                    self.validate_loaded_v3_child(&reloaded_thread.thread, parent_thread_id)?;
                }
                let residency_pin = self
                    .runtime
                    .pin_v2_residency(&reloaded_thread.thread)
                    .await?;
                self.runtime.registry.clear_evicted_environments(thread_id);
                residency_slot.commit();
                let child_agent_path = notification_source.get_agent_path();
                let child_reference = child_agent_path
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| reloaded_thread.thread_id.to_string());
                self.maybe_start_completion_watcher(
                    &reloaded_thread.thread,
                    Some(notification_source),
                    child_reference,
                    child_agent_path,
                    MultiAgentVersion::V3,
                )
                .await;
                // Register before listeners can forward events from the resumed thread.
                if let Some(client_metadata) = subagent_analytics {
                    reloaded_thread
                        .thread
                        .emit_subagent_session_started(
                            client_metadata,
                            Some(stored_thread.created_at),
                        )
                        .await;
                }
                state.notify_thread_created(reloaded_thread.thread_id);
                Ok(residency_pin)
            }
            Err(err) => {
                if let Ok(thread) = state.get_thread(thread_id).await {
                    if let Some(parent_thread_id) = owner_thread_id {
                        self.validate_loaded_v3_child(&thread, parent_thread_id)?;
                    }
                    self.runtime.registry.clear_evicted_environments(thread_id);
                    drop(residency_slot);
                    return self.runtime.pin_v2_residency(&thread).await;
                }
                Err(err)
            }
        }
    }

    pub(super) async fn spawn_agent_internal(
        &self,
        config: Config,
        initial_input: SpawnInitialInput,
        session_source: Option<SessionSource>,
        options: SpawnAgentOptions,
    ) -> CodexResult<(LiveAgent, ThreadConfigSnapshot)> {
        let membership = self.runtime.admit_start()?;
        self.spawn_with_receipt(config, initial_input, session_source, options, membership)
            .await
            .and_then(|spawned| match spawned.post_admission_warning {
                Some(warning) => Err(CodexErr::Fatal(format!(
                    "agent {} may already have accepted input: {warning}; do not respawn or resend",
                    spawned.agent.thread_id,
                ))),
                None => Ok((spawned.agent, spawned.config)),
            })
    }

    pub(super) async fn spawn_agent_owned(
        &self,
        config: Config,
        initial_input: SpawnInitialInput,
        session_source: Option<SessionSource>,
        options: SpawnAgentOptions,
        membership: AgentTreeMembership,
    ) -> CodexResult<SpawnedAgent> {
        Ok(self
            .spawn_agent_prepared(
                config,
                initial_input,
                session_source,
                options,
                membership,
                tokio_util::sync::CancellationToken::new(),
            )
            .await?
            .commit())
    }

    pub(super) async fn spawn_agent_prepared(
        &self,
        config: Config,
        initial_input: SpawnInitialInput,
        session_source: Option<SessionSource>,
        options: SpawnAgentOptions,
        membership: AgentTreeMembership,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> CodexResult<PreparedAgentSpawn> {
        let preserve_admitted_input = matches!(
            &initial_input,
            SpawnInitialInput::UserControlled { input: Some(_), .. }
        );
        let (model_input_origin, initial_input) = match initial_input {
            SpawnInitialInput::ModelInput { input, origin } => {
                (Some(origin), SpawnInitialInput::UserInput(input))
            }
            initial_input => (None, initial_input),
        };
        let spawn_started_at = Instant::now();
        let state = self.runtime.upgrade()?;
        let parent_thread_id = session_source
            .as_ref()
            .and_then(SessionSource::parent_thread_id)
            .or(options.parent_thread_id);
        let parent = match parent_thread_id {
            Some(parent_id) => Some(state.get_thread(parent_id).await?),
            None => None,
        };
        let _parent_guard = match &parent {
            Some(parent) => Some(
                state
                    .v2_spawn_resume_lock(parent.session.thread_id())
                    .try_lock_owned()
                    .map_err(|_| {
                        CodexErr::InvalidRequest(
                            "spawn owner is busy; retry after its current lifecycle operation"
                                .into(),
                        )
                    })?,
            ),
            None => None,
        };
        if let Some(parent) = &parent {
            let current = state.get_thread(parent.session.thread_id()).await?;
            if !Arc::ptr_eq(parent, &current)
                || !parent.is_running()
                || !self
                    .runtime
                    .shares_tree_with(&parent.session.services.local_agent_runtime)
            {
                return Err(CodexErr::InvalidRequest(
                    "spawn parent changed or belongs to another control".into(),
                ));
            }
            parent.session.submission_admission.check_ready()?;
            parent.ensure_not_unloading()?;
        }
        if let Some(origin) = &model_input_origin
            && parent
                .as_ref()
                .is_none_or(|parent| parent.session.presentation_id() != origin.sender)
        {
            return Err(CodexErr::InvalidRequest(
                "model spawn source no longer matches its captured parent".into(),
            ));
        }
        let task_path = match options.task.as_deref() {
            Some(task) => {
                let parent = parent.as_ref().ok_or_else(|| {
                    CodexErr::InvalidRequest("task requires a parent agent".into())
                })?;
                Some(
                    self.resolve_new_agent_task_path(parent.session.thread_id(), task)
                        .await?,
                )
            }
            None => None,
        };
        self.sync_durable_agent_nickname_reservations().await?;
        let multi_agent_version = state
            .effective_multi_agent_version_for_spawn(
                &InitialHistory::New,
                session_source.as_ref(),
                parent_thread_id,
                /*forked_from_thread_id*/ None,
                &config,
            )
            .await;
        if multi_agent_version == MultiAgentVersion::V3
            && matches!(&initial_input, SpawnInitialInput::UserControlled { .. })
        {
            return Err(CodexErr::InvalidRequest(
                "V3 worker creation requires its native parent route".into(),
            ));
        }
        let product_sku = config.apps_mcp_product_sku.clone();
        if let Some(session_source) = session_source.as_ref() {
            self.ensure_execution_capacity(multi_agent_version, session_source)?;
        }
        let child_thread_id = if let (Some(parent), Some(generate)) =
            (parent_thread_id, &state.child_thread_id_generator)
        {
            generate(parent)
        } else {
            self.runtime.generate_thread_id()
        };
        let spawn_uses_v2_residency = multi_agent_version.uses_v2_runtime()
            && session_source
                .as_ref()
                .is_some_and(is_v2_resident_session_source);
        let (residency_slot, residency_reservation) = if spawn_uses_v2_residency {
            let residency_reservation_started_at = Instant::now();
            let residency_slot = self
                .reserve_v2_residency_slot(&state, &config, &membership, child_thread_id)
                .await?;
            (
                Some(residency_slot),
                Some(residency_reservation_started_at.elapsed()),
            )
        } else {
            (None, None)
        };
        let reservation_max_threads = if spawn_uses_v2_residency {
            None
        } else {
            self.runtime.subagent_limit(&config, multi_agent_version)
        };
        let mut reservation = self
            .runtime
            .registry
            .reserve_spawn_slot(reservation_max_threads)?;
        let inherited_environments = match &options.environments {
            Some(environments) => Some(environments.clone()),
            None => {
                self.inherited_environments_for_source(&state, session_source.as_ref())
                    .await
            }
        };
        // Omitted plugin choices follow the parent even when no history is copied.
        // Explicit choices, including an empty list, belong to the spawning turn.
        let mut disabled_plugin_ids = options.disabled_plugin_ids.clone();
        if disabled_plugin_ids.is_none()
            && let Some(parent_thread_id) = parent_thread_id
            && let Ok(parent_thread) = state.get_thread(parent_thread_id).await
        {
            disabled_plugin_ids = Some(
                parent_thread
                    .thread_settings_snapshot()
                    .await
                    .disabled_plugin_ids,
            );
        }
        let inherited_exec_policy =
            inherited_exec_policy_for_source(&state, session_source.as_ref(), &config).await;
        let (session_source, mut agent_metadata) = match session_source {
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                agent_role,
                ..
            })) => {
                let (session_source, agent_metadata) = self.prepare_thread_spawn(
                    &mut reservation,
                    &config,
                    parent_thread_id,
                    depth,
                    agent_path,
                    agent_role,
                    /*preferred_agent_nickname*/ None,
                )?;
                (Some(session_source), agent_metadata)
            }
            other => (other, AgentMetadata::default()),
        };
        let notification_source = session_source.clone();

        // Capture child defaults once. Copying conversation history must not change
        // the capabilities of the turn which requested the spawn.
        let mut start_options = StartThreadOptions {
            request_country: options.request_country.clone(),
            session_source: session_source.clone(),
            thread_source: session_source.as_ref().map(|_| ThreadSource::Subagent),
            environments: options
                .environments
                .as_ref()
                .map(TurnEnvironmentSnapshot::inheritable_requests),
            inherited_environments,
            disabled_plugin_ids,
            ..StartThreadOptions::new(config.clone())
        };
        let mut cyber_access_program = options.cyber_access_program;
        let mut inherited_program_to_resolve = None;
        if let Some(parent_id) = session_source
            .as_ref()
            .and_then(SessionSource::parent_thread_id)
            && let Ok(parent) = state.get_thread(parent_id).await
        {
            let turn = match options.parent_turn_id.as_deref() {
                Some(id) => parent.session.turn_context_for_sub_id(id).await,
                None => None,
            };
            let spawn_owner = helper_daybreak::eligible_owner(&parent.session);
            if options.cyber_access_program_source == SpawnProgramSource::ParentTurn
                && let Some(resolution) = turn.as_ref().and_then(|turn| {
                    turn.extension_data
                        .get::<helper_daybreak::turn::SavedProgramResolution>()
                })
            {
                resolution
                    .validate()
                    .map_err(|err| err.with_agent_context(AgentErrorContext::ChildStartup))?;
                // Carry the saved choice. The child resolves it for its own model and account.
                cyber_access_program = None;
            }
            if config.features.enabled(Feature::DaybreakProgramPropagation)
                && let Some(enrollment) = parent
                    .thread_extension_data()
                    .get::<helper_daybreak::Enrollment>()
                && parent
                    .session
                    .get_config()
                    .await
                    .features
                    .enabled(Feature::DaybreakProgramPropagation)
            {
                start_options
                    .thread_extension_init
                    .insert(helper_daybreak::Enrollment::NativeHelper);
                if let Some(turn) = turn {
                    let propagate_program = spawn_owner.is_some()
                        && turn.config.model_provider_id
                            == codex_model_provider_info::OPENAI_PROVIDER_ID
                        && codex_model_provider::provider_uses_first_party_auth_path(
                            turn.provider.info(),
                        )
                        && config.model_provider_id
                            == codex_model_provider_info::OPENAI_PROVIDER_ID
                        && config
                            .model_provider
                            .supports_cyber_access_programs(&config.model_provider_id)
                        && codex_model_provider::provider_uses_first_party_auth_path(
                            &config.model_provider,
                        );
                    if propagate_program
                        && options.cyber_access_program_source == SpawnProgramSource::ParentTurn
                    {
                        inherited_program_to_resolve = cyber_access_program;
                    }
                    if let Some(intent) = helper_daybreak::spawning_intent(
                        &parent.session,
                        &turn,
                        &enrollment,
                        spawn_owner.as_ref(),
                    )
                    .await
                    {
                        // A read failure must not become an immutable default on a live child.
                        if propagate_program
                            && (options.cyber_access_program.is_none()
                                || options.cyber_access_program_source
                                    == SpawnProgramSource::ParentTurn)
                            && let Err(error) = &intent.choice
                        {
                            return Err(CodexErr::InvalidRequest(error.clone())
                                .with_agent_context(AgentErrorContext::ChildStartup));
                        }
                        if intent.choice.is_ok() {
                            start_options.thread_extension_init.insert(intent);
                        }
                    }
                }
            }
        }
        if options.environments.is_none()
            && let Some(parent) = parent.as_ref()
        {
            let roots = combine_selected_capability_roots(
                &parent.session.services.selected_capability_roots,
                start_options
                    .inherited_environments
                    .as_ref()
                    .map(TurnEnvironmentSnapshot::selected_capability_roots),
            );
            start_options.thread_extension_init.insert(roots);
        }
        let fork_context = match (session_source, options.fork_mode.as_ref()) {
            (Some(session_source), Some(_)) => {
                let fork_context_started_at = Instant::now();
                let (initial_history, history_mode) = prepare_forked_history(
                    &state,
                    &session_source,
                    &options,
                    &config,
                    multi_agent_version,
                )
                .await
                .map_err(|err| err.with_agent_context(AgentErrorContext::ForkHistory))?;
                start_options.initial_history = initial_history;
                start_options.history_mode = history_mode;
                Some(fork_context_started_at.elapsed())
            }
            (Some(_), None) => {
                if let Some(parent_thread_id) = parent_thread_id
                    && let Ok(parent_thread) = state.get_thread(parent_thread_id).await
                {
                    (start_options.history_mode, start_options.dynamic_tools) =
                        fresh_child_history_and_tools(&parent_thread, &config, multi_agent_version)
                            .await;
                }
                None
            }
            (None, _) => None,
        };
        // Fork startup can persist copied history before returning a live child.
        // Publish its deletion relationship before any child storage is created.
        // Parent admission may already hold a lifecycle gate. Reject a busy child gate
        // instead of waiting on the same gate or creating a cross-thread cycle.
        let child_guard = state
            .agent_lifecycle_lock(child_thread_id)
            .try_lock_owned()
            .map_err(|_| {
                CodexErr::InvalidRequest(format!(
                    "thread {child_thread_id} is busy; retry after its current lifecycle operation",
                ))
                .with_agent_context(AgentErrorContext::ChildStartup)
            })?;
        if state.threads.read().await.contains_key(&child_thread_id) {
            return Err(CodexErr::InvalidRequest(format!(
                "thread {child_thread_id} is already running",
            ))
            .with_agent_context(AgentErrorContext::ChildStartup));
        }
        start_options.reserved_thread_id = Some(child_thread_id);
        let mut pending_spawn = PendingSpawn::prepare(
            self.clone(),
            Arc::clone(&state),
            child_thread_id,
            _parent_guard,
            membership,
            residency_slot,
        );
        pending_spawn.set_child_guard(child_guard);
        let setup = async {
        let edge_write_started_at = Instant::now();
        let control = self.clone();
        let source = notification_source.clone();
        let ephemeral = config.ephemeral;
        pending_spawn.set_edge_write(tokio::spawn(
            async move {
                control
                    .persist_thread_spawn_for_source(
                        ephemeral,
                        child_thread_id,
                        source.as_ref(),
                        super::aliases::ThreadSpawnPersistence::New { task_path },
                    )
                    .await
            }
            .in_current_span()
            .with_current_subscriber(),
        ));
        let persisted = pending_spawn.wait_for_edge().await?;
        let edge_write = edge_write_started_at.elapsed();
        let child_create_started_at = Instant::now();
        let new_thread = state
            .spawn_child_thread(
                crate::thread_manager::ThreadRegistrationMode::Deferred,
                start_options,
                self.clone(),
                parent_thread_id,
                inherited_exec_policy,
                options.service_tier,
            )
            .await
            .map_err(|err| err.with_agent_context(AgentErrorContext::ChildStartup))?;
        let child_create = child_create_started_at.elapsed();
        agent_metadata.agent_id = Some(new_thread.thread_id);
        pending_spawn.attach_child(Arc::clone(&new_thread.thread));
        if cancellation.is_cancelled() {
            return Err(CodexErr::InvalidRequest("spawn caller cancelled before publication".into()));
        }
        let durability_wait_started_at = Instant::now();
        if options.fork_mode.is_some()
            || notification_source.as_ref().is_some_and(SessionSource::is_non_root_agent)
        {
            new_thread.thread.ensure_rollout_materialized().await;
            new_thread.thread.flush_rollout().await?;
        }
        if let Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })) =
            notification_source.as_ref()
        {
            let client_metadata = match &parent {
                Some(parent) => parent.session.app_server_client_metadata().await,
                None => crate::session::session::AppServerClientMetadata {
                    client_name: None, client_version: None,
                },
            };
            new_thread
                .thread
                .emit_subagent_session_started(client_metadata, /*resumed_created_at*/ None)
                .await;
        }

        let child_reference = agent_metadata
            .agent_path
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| new_thread.thread_id.to_string());
        // Attach before exposing the child or submitting its first input so an early failure
        // cannot publish a watcher-owned terminal without a consumer.
        if let (Some(parent), Some(source)) = (&parent, &notification_source) {
            self.bind_completion_watcher_with_parent(
                &new_thread.thread, parent, source.clone(), child_reference,
                agent_metadata.agent_path.clone(),
                new_thread
                    .thread
                    .multi_agent_version()
                    .unwrap_or(MultiAgentVersion::V1),
            )?;
        }
        state.publish_restored_thread(&new_thread.thread, parent.as_ref(), || {
            if !reservation.commit_if_absent(agent_metadata.clone()) {
                return Err(CodexErr::InvalidRequest("spawn registration changed during setup".into()));
            }
            pending_spawn.commit_residency();
            Ok(())
        }).await?;
        new_thread.thread.emit_thread_ready_lifecycle().await;
        let durability_wait = edge_write + durability_wait_started_at.elapsed();

        // Capture startup settings before the child can publish metadata for a later turn.
        let spawn_config = if multi_agent_version.uses_v2_runtime() {
            Some(effective_spawn_config(&new_thread.thread).await?)
        } else {
            None
        };

        if let Some(inherited) = inherited_program_to_resolve
            && inherited != codex_protocol::turn_input::CyberAccessProgram::Standard
            && let Some(model) = new_thread
                .thread
                .thread_extension_data()
                .get::<codex_protocol::openai_models::ModelInfo>()
            && model
                .available_access_programs
                .as_ref()
                .is_some_and(|programs| !programs.cyber.contains(&inherited))
        {
            // Preserve the parent's turn override, adapting Blue/Red to the child model.
            // The separately captured saved choice remains the default for later turns.
            cyber_access_program = helper_daybreak::turn::select_program(
                &model,
                codex_protocol::openai_models::SavedDaybreakChoice::On,
                helper_daybreak::turn::SavedProgramContext::Helper,
            )
            .map_err(CodexErr::InvalidRequest)?
            .or(Some(inherited));
        }
        let start_options = TurnStartOptions {
            parent_turn_id: options.parent_turn_id,
            turn_trigger: options.turn_trigger,
            root_turn_id: options.root_turn_id,
            cyber_access_program,
            inherited_client_metadata: options.inherited_client_metadata,
            ..Default::default()
        };
        let input_admission_started_at = Instant::now();
        let mut post_admission_warning = None;
        let mut input_outcome = None;
        if cancellation.is_cancelled() {
            return Err(CodexErr::InvalidRequest("spawn caller cancelled before input".into()));
        }
        pending_spawn.release_input_gate();
        // The outer spawn worker owns admission. Avoid a nested worker whose lost JoinHandle
        // could be mistaken for a definite rejection after input has already been enqueued.
        pending_spawn.begin_input_attempt();
        let submission: CodexResult<()> = async { match initial_input {
            SpawnInitialInput::UserControlled { input, task_preview } => {
                let observer = parent.as_ref().ok_or_else(|| {
                    CodexErr::InvalidRequest("user spawn requires its exact source runtime".into())
                })?;
                let _child_guard = state.acquire_live_agent_lifecycle(new_thread.thread_id).await?;
                self.require_current_agent_ownership(new_thread.thread_id).await?;
                if !Arc::ptr_eq(&new_thread.thread, &state.get_thread(new_thread.thread_id).await?) {
                    return Err(CodexErr::ThreadNotFound(new_thread.thread_id));
                }
                match input {
                    Some(input) => self.dispatch_user_input_locked(
                        &new_thread.thread,
                        super::user_dispatch::ObservedUserInputRequest {
                            input: super::AgentControlInput::User(input), start_options, observer: observer.session.presentation_id(),
                            observation: super::user_dispatch::UserObservation::Install(options.response_observation),
                            dispatch: super::user_dispatch::UserDispatch::Prompt(codex_protocol::turn_input::TurnInputMode::StartOrSteer),
                            task_preview,
                        },
                    ).await?.into_user_result().await.map(|submission| {
                        input_outcome = Some(submission.input_outcome);
                        post_admission_warning = submission.post_admission_warning;
                    }),
                    None => {
                        let _transaction = self.acquire_response_observation_transaction(observer.session.presentation_id()).await;
                        self.install_response_observer(
                            observer, &new_thread.thread, options.response_observation,
                            ResponseObservationBinding::NextTurn,
                            super::response_observer::ResponseObserverStart::FutureOnly,
                        ).await
                    }
                }
            }
            SpawnInitialInput::UserInput(input) => {
                if let Some(observer) = &parent {
                    let _child_guard = state.acquire_live_agent_lifecycle(new_thread.thread_id).await?;
                    self.require_current_agent_ownership(new_thread.thread_id).await?;
                    if !Arc::ptr_eq(&new_thread.thread, &state.get_thread(new_thread.thread_id).await?) {
                        return Err(CodexErr::ThreadNotFound(new_thread.thread_id));
                    }
                    let input = match &model_input_origin {
                        Some(origin) => self.attribute_resolved_model_input(
                            origin.sender, new_thread.thread_id, &origin.sender_turn_id, /*batch_id*/ None, input,
                        ).await?,
                        None => super::AgentControlInput::resolved_user(input),
                    };
                    let submission = self.dispatch_user_input_locked(
                        &new_thread.thread,
                        super::user_dispatch::ObservedUserInputRequest {
                            input, start_options,
                            observer: observer.session.presentation_id(),
                            observation: super::user_dispatch::UserObservation::Install(options.response_observation),
                            dispatch: super::user_dispatch::UserDispatch::Prompt(codex_protocol::turn_input::TurnInputMode::StartOrSteer),
                            task_preview: None,
                        },
                    ).await?;
                    drop(_child_guard);
                    submission.into_user_result().await.map(|submission| {
                        input_outcome = Some(submission.input_outcome);
                        post_admission_warning = submission.post_admission_warning;
                    })
                } else {
                    let residency = self.runtime.pin_v2_residency(&new_thread.thread).await?;
                    match new_thread.thread.io.submit_observed_turn_input(
                        &new_thread.thread.session,
                        TurnInputRequest::user_input(input).on_start(start_options),
                        codex_protocol::turn_input::TurnInputMode::StartOrSteer,
                        residency,
                    ).await {
                        Ok(crate::session::ObservedTurnInputSubmission::Admitted { .. }) => Ok(()),
                        Ok(crate::session::ObservedTurnInputSubmission::AdmittedWithoutObservation { warning, .. })
                        | Ok(crate::session::ObservedTurnInputSubmission::Indeterminate { warning, .. }) => {
                            post_admission_warning = Some(warning);
                            Ok(())
                        }
                        Ok(crate::session::ObservedTurnInputSubmission::NotSubmitted { reason }) => {
                            Err(CodexErr::InvalidRequest(format!("spawn input was not submitted: {reason:?}")))
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            SpawnInitialInput::ModelInput { .. } => {
                unreachable!("model authorship was separated before spawn setup")
            }
            SpawnInitialInput::InterAgentCommunication(communication, context) => {
                self.send_inter_agent_communication_after_capacity_check(
                    new_thread.thread_id, &state, CapturedRecipient::Loaded(Arc::clone(&new_thread.thread)),
                    communication, context, start_options,
                ).await.map(|_| ())
            }
        } }.await;
        if let Err(error) = submission {
            pending_spawn.input_rejected();
            return Err(error.with_agent_context(AgentErrorContext::InputAdmission));
        }
        let input_admission = input_admission_started_at.elapsed();

        if post_admission_warning.is_none()
            && input_outcome != Some(crate::agent::UserAgentInputOutcome::Unknown)
        {
            pending_spawn.input_settled();
        }
        let handoff = pending_spawn.reacquire_input_gate().await;
        if let Err(error) = handoff {
            if preserve_admitted_input && input_outcome.is_some() {
                let warning = format!("input was accepted before runtime handoff changed: {error}");
                post_admission_warning = Some(match post_admission_warning {
                    Some(existing) => format!("{existing}; {warning}"),
                    None => warning,
                });
                pending_spawn.begin_input_attempt();
            } else {
                return Err(error);
            }
        }
        if cancellation.is_cancelled() {
            return Err(CodexErr::InvalidRequest("spawn caller cancelled before handoff".into()));
        }

        let status = self.get_status(new_thread.thread_id).await;
        let config = match spawn_config {
            Some(config) => config,
            None => new_thread.thread.config_snapshot().await,
        };
        let agent = LiveAgent {
            thread_id: new_thread.thread_id,
            metadata: agent_metadata,
            status,
        };
        let session_telemetry = new_thread
            .thread
            .session_telemetry()
            .with_product_sku(product_sku.as_deref());
        record_spawn_success(
            &session_telemetry,
            options.fork_mode.as_ref(),
            multi_agent_version,
            SpawnMeasurements {
                history_mode: config.history_mode,
                residency_reservation,
                fork_context,
                child_create,
                durability_wait,
                input_admission,
                total: spawn_started_at.elapsed(),
            },
        );
        Ok(SpawnedAgent {
            runtime: crate::agent::UserAgentRuntime::capture(&new_thread.thread),
            agent, config, alias: persisted.alias, post_admission_warning, input_outcome,
        })
        }.await;
        match setup {
            Ok(spawned) => Ok(PreparedAgentSpawn {
                spawned,
                cleanup: pending_spawn,
            }),
            Err(error) => Err(pending_spawn.rollback(error).await),
        }
    }
}

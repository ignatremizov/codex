//! Reload a V2 runtime using its canonical identity and the current owner's authority.

use super::restore_environments::explicit_workspace_environments;
use super::restore_metadata::apply_restored_agent_model;
use super::restore_metadata::apply_restored_v2_agent_role;
use super::restore_metadata::canonical_agent_path;
use super::*;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::history::load_agent_model_context;
use crate::agents_md_manager::SessionInstructions;
use crate::codex_thread::CodexThread;
use crate::config::PermissionProfileSnapshot;
use codex_protocol::intersect_effective_permission_profiles;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_utils_path_uri::PathUri;

impl LocalAgentControl {
    /// Retain the returned residency pin until input has reached the restored runtime.
    pub(crate) async fn ensure_v2_agent_loaded(
        &self,
        config: Config,
        thread_id: ThreadId,
        parent: Option<Arc<CodexThread>>,
    ) -> CodexResult<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        let control = self.clone();
        let membership = self.runtime.admit_start()?;
        tokio::spawn(async move {
            let _membership = membership;
            control
                .ensure_v2_agent_loaded_serialized(config, thread_id, parent)
                .await
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("agent restoration worker failed: {error}")))?
    }

    async fn ensure_v2_agent_loaded_serialized(
        &self,
        config: Config,
        thread_id: ThreadId,
        parent: Option<Arc<CodexThread>>,
    ) -> CodexResult<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        let state = self.runtime.upgrade()?;
        let resume_lock = state.v2_spawn_resume_lock(thread_id);
        let _resume_guard = resume_lock.lock_owned().await;
        state.check_restoration_fence(thread_id)?;
        if let Ok(thread) = state.get_thread(thread_id).await {
            let (_, residency_pin) = self
                .ensure_v2_agent_loaded_from_source_and_history(
                    config,
                    thread_id,
                    thread.session_source.clone(),
                    /*initial_history_override*/ None,
                    /*client_mcp_extensions_override*/ None,
                    parent,
                )
                .await?;
            return Ok(residency_pin);
        }
        let stored_thread = state
            .read_stored_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        let history =
            load_agent_model_context(&state, thread_id, stored_thread.history_mode).await?;
        let initial_history = InitialHistory::Resumed(ResumedHistory {
            history_revision: history.revision,
            conversation_id: thread_id,
            history: Arc::new(history.items),
            rollout_path: stored_thread.rollout_path,
        });
        if initial_history.get_multi_agent_version() != Some(MultiAgentVersion::V2) {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let canonical_session_source = initial_history
            .get_resumed_session_sources()
            .map(|(session_source, _)| session_source)
            .unwrap_or(stored_thread.source);
        let canonical_session_source = if self.current_agent_alias(thread_id).await?.is_some() {
            self.require_current_agent_ownership(thread_id).await?;
            self.canonical_controlled_resume_source(thread_id, canonical_session_source)
                .await?
        } else {
            canonical_session_source
        };
        let (_, residency_pin) = self
            .ensure_v2_agent_loaded_from_source_and_history(
                config,
                thread_id,
                canonical_session_source,
                Some(initial_history),
                /*client_mcp_extensions_override*/ None,
                parent,
            )
            .await?;
        Ok(residency_pin)
    }

    pub(crate) async fn ensure_v2_agent_loaded_from_history(
        &self,
        config: Config,
        thread_id: ThreadId,
        canonical_session_source: SessionSource,
        initial_history: InitialHistory,
        client_mcp_extensions: ClientMcpExtensions,
        parent: Arc<CodexThread>,
    ) -> CodexResult<Arc<CodexThread>> {
        self.ensure_v2_agent_loaded_from_source_and_history(
            config,
            thread_id,
            canonical_session_source,
            Some(initial_history),
            Some(client_mcp_extensions),
            Some(parent),
        )
        .await
        .map(|(thread, _)| thread)
    }

    async fn ensure_v2_agent_loaded_from_source_and_history(
        &self,
        config: Config,
        thread_id: ThreadId,
        canonical_session_source: SessionSource,
        initial_history_override: Option<InitialHistory>,
        client_mcp_extensions_override: Option<ClientMcpExtensions>,
        expected_parent: Option<Arc<CodexThread>>,
    ) -> CodexResult<(
        Arc<CodexThread>,
        Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    )> {
        let state = self.runtime.upgrade()?;
        state.check_restoration_fence(thread_id)?;
        let parent_id = canonical_session_source.parent_thread_id().or_else(|| {
            initial_history_override
                .as_ref()
                .and_then(InitialHistory::get_resumed_parent_thread_id)
        });
        let parent_id = match (parent_id, initial_history_override.as_ref()) {
            (None, None) => state
                .get_thread(thread_id)
                .await
                .ok()
                .and_then(|thread| thread.session.spawn_parent_thread_id()),
            (parent_id, _) => parent_id,
        };
        let owner = self
            .capture_restoration_owner(&state, parent_id, expected_parent, MultiAgentVersion::V2)
            .await?;
        let parent = &owner.parent;
        if let Ok(thread) = state.get_thread(thread_id).await {
            self.validate_loaded_v2_agent(&thread, Some(&canonical_session_source))?;
            let expected_rollout_path = initial_history_override.as_ref().and_then(
                |initial_history| match initial_history {
                    InitialHistory::Resumed(resumed) => resumed.rollout_path.as_deref(),
                    InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
                        None
                    }
                },
            );
            self.validate_loaded_rollout_path(&thread, expected_rollout_path)?;
            let last_task_message = self
                .runtime
                .registry
                .agent_metadata_for_thread(thread_id)
                .and_then(|metadata| metadata.last_task_message);
            let metadata_replacement = self.runtime.registry.reserve_agent_metadata_replacement(
                thread_id,
                AgentMetadata {
                    agent_id: Some(thread_id),
                    agent_path: canonical_agent_path(&canonical_session_source),
                    agent_nickname: canonical_session_source.get_nickname(),
                    agent_role: canonical_session_source.get_agent_role(),
                    last_task_message,
                },
            )?;
            state
                .publish_restored_thread(&thread, parent.as_ref(), || metadata_replacement.commit())
                .await?;
            // Refresh residency while the child lifecycle reservation excludes eviction.
            let residency_pin = self.runtime.pin_v2_residency(&thread).await?;
            return Ok((thread, residency_pin));
        }
        let previous_metadata = self.runtime.registry.agent_metadata_for_thread(thread_id);
        let last_task_message = previous_metadata
            .as_ref()
            .and_then(|metadata| metadata.last_task_message.clone());
        let metadata_replacement = self.runtime.registry.reserve_agent_metadata_replacement(
            thread_id,
            AgentMetadata {
                agent_id: Some(thread_id),
                agent_path: canonical_agent_path(&canonical_session_source),
                agent_nickname: canonical_session_source.get_nickname(),
                agent_role: canonical_session_source.get_agent_role(),
                last_task_message,
            },
        )?;
        let load_result = self
            .ensure_v2_agent_loaded_inner(
                config,
                thread_id,
                Some(canonical_session_source.clone()),
                initial_history_override,
                client_mcp_extensions_override,
                &owner,
            )
            .await;
        match load_result {
            Ok((thread, residency_slot, created_at)) => {
                let residency_pin = match self
                    .publish_restored_agent(
                        &thread,
                        parent.as_ref(),
                        true,
                        Some(created_at),
                        || metadata_replacement.commit(),
                    )
                    .await
                {
                    Ok(pin) => pin,
                    Err(error) => {
                        return Err(self.cleanup_unpublished_restoration(&thread, error).await);
                    }
                };
                residency_slot.commit();
                self.runtime.registry.clear_evicted_environments(thread_id);
                Ok((thread, residency_pin))
            }
            Err(err) => Err(err),
        }
    }

    async fn ensure_v2_agent_loaded_inner(
        &self,
        mut config: Config,
        thread_id: ThreadId,
        canonical_session_source: Option<SessionSource>,
        initial_history_override: Option<InitialHistory>,
        client_mcp_extensions_override: Option<ClientMcpExtensions>,
        owner: &super::restore_metadata::RestorationOwner,
    ) -> CodexResult<(
        Arc<CodexThread>,
        super::residency::V2ResidencySlot,
        chrono::DateTime<chrono::Utc>,
    )> {
        let state = self.runtime.upgrade()?;
        let captured_parent = owner.parent.as_ref();
        let explicit_resume = client_mcp_extensions_override.is_some();
        let expected_rollout_path = initial_history_override
            .as_ref()
            .and_then(|initial_history| match initial_history {
                InitialHistory::Resumed(resumed) => resumed.rollout_path.clone(),
                InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
            });
        if let Ok(thread) = state.get_thread(thread_id).await {
            return Err(CodexErr::InvalidRequest(format!(
                "thread {} became live while preparing restoration",
                thread.session.thread_id()
            )));
        }
        let evicted_environments = self.runtime.registry.evicted_environments(thread_id);
        let evicted_permissions = evicted_environments.as_ref().map(|evicted| {
            (
                evicted.config.permissions.clone(),
                evicted.config.approvals_reviewer,
                evicted.config.requested_approvals_reviewer,
            )
        });
        let independent_service_tier = evicted_environments
            .as_ref()
            .filter(|evicted| evicted.has_independent_service_tier)
            .map(|evicted| evicted.config.service_tier.clone());
        let mut environment_selections = evicted_environments
            .as_ref()
            .map(|environments| environments.selections.clone());
        let evicted_environments = evicted_environments.map(|environments| environments.bindings);
        let registered_metadata = self
            .runtime
            .registry
            .agent_metadata_for_thread(thread_id)
            .or_else(|| {
                canonical_session_source
                    .as_ref()
                    .map(|canonical_session_source| AgentMetadata {
                        agent_id: Some(thread_id),
                        agent_path: canonical_session_source.get_agent_path(),
                        agent_nickname: canonical_session_source.get_nickname(),
                        agent_role: canonical_session_source.get_agent_role(),
                        last_task_message: None,
                    })
            })
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        let registered_parent_thread_id = registered_metadata
            .agent_path
            .as_ref()
            .and_then(|agent_path| agent_path.as_str().rsplit_once('/'))
            .and_then(|(parent_path, _)| AgentPath::try_from(parent_path).ok())
            .and_then(|parent_path| self.runtime.registry.agent_id_for_path(&parent_path));

        let stored_thread = state
            .read_stored_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        let stored_model = stored_thread.model.clone();
        let created_at = stored_thread.created_at;
        let stored_model_provider = stored_thread.model_provider.clone();
        let stored_reasoning_effort = stored_thread.reasoning_effort.clone();
        let (stored_source, stored_parent_thread_id, initial_history) =
            match initial_history_override {
                Some(initial_history) => {
                    let stored_source = canonical_session_source
                        .clone()
                        .or_else(|| {
                            initial_history
                                .get_resumed_session_sources()
                                .map(|(session_source, _)| session_source)
                        })
                        .unwrap_or_default();
                    let stored_parent_thread_id = initial_history
                        .get_resumed_parent_thread_id()
                        .or_else(|| stored_source.parent_thread_id());
                    (stored_source, stored_parent_thread_id, initial_history)
                }
                None => {
                    let stored_source = stored_thread.source.clone();
                    let stored_parent_thread_id = stored_thread.parent_thread_id;
                    let history =
                        load_agent_model_context(&state, thread_id, stored_thread.history_mode)
                            .await?;
                    let initial_history = InitialHistory::Resumed(ResumedHistory {
                        history_revision: history.revision,
                        conversation_id: thread_id,
                        history: Arc::new(history.items),
                        rollout_path: stored_thread.rollout_path,
                    });
                    (stored_source, stored_parent_thread_id, initial_history)
                }
            };
        if initial_history.get_multi_agent_version() != Some(MultiAgentVersion::V2) {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let resumed_session_source = initial_history
            .get_resumed_session_sources()
            .map(|(session_source, _)| session_source)
            .unwrap_or_else(|| stored_source.clone());
        let has_canonical_session_source = canonical_session_source.is_some();
        let session_source = canonical_session_source.unwrap_or_else(|| {
            if resumed_session_source.is_non_root_agent() {
                resumed_session_source
            } else if let (Some(parent_thread_id), Some(agent_path)) = (
                registered_parent_thread_id,
                registered_metadata.agent_path.clone(),
            ) {
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id,
                    depth: i32::try_from(
                        agent_path.as_str().matches('/').count().saturating_sub(1),
                    )
                    .unwrap_or(i32::MAX),
                    agent_path: Some(agent_path),
                    agent_nickname: registered_metadata.agent_nickname.clone(),
                    agent_role: registered_metadata.agent_role.clone(),
                })
            } else if stored_source.is_non_root_agent() {
                stored_source
            } else {
                resumed_session_source
            }
        });
        let parent_thread_id = if has_canonical_session_source {
            // Specialized subagent sources keep their source tag while explicit canonical
            // parent metadata still identifies their owning runtime.
            session_source
                .parent_thread_id()
                .or_else(|| initial_history.get_resumed_parent_thread_id())
        } else {
            initial_history
                .get_resumed_parent_thread_id()
                .or(stored_parent_thread_id)
                .or(registered_parent_thread_id)
                .or_else(|| session_source.parent_thread_id())
        };
        let has_current_alias = self.current_agent_alias(thread_id).await?.is_some();
        if has_current_alias {
            self.require_current_agent_ownership(thread_id).await?;
        }
        let InitialHistory::Resumed(resumed) = &initial_history else {
            return Err(CodexErr::ThreadNotFound(thread_id));
        };
        let history_session_id = self
            .resume_history_session_id(thread_id, &resumed.history)
            .await?;
        if !has_current_alias && history_session_id != self.session_id() {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        // Alias-owned topology can change through explicit adoption without modifying the
        // original rollout. The supplied source was resolved from that current graph; its
        // captured live parent must still match, even when the historical parent differs.
        if (!has_current_alias
            && (initial_history
                .get_resumed_parent_thread_id()
                .is_some_and(|id| Some(id) != parent_thread_id)
                || stored_parent_thread_id.is_some_and(|id| Some(id) != parent_thread_id)))
            || captured_parent.map(|parent| parent.session.thread_id()) != parent_thread_id
        {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot resume multi-agent v2 child {thread_id}: recorded parent ownership is inconsistent"
            )));
        }
        let parent_context = if let Some(parent) = captured_parent {
            let turn = parent
                .session
                .new_turn_with_default_settings(Uuid::now_v7().to_string(), Default::default())
                .await;
            if !explicit_resume {
                config = build_agent_resume_config(&turn).map_err(|_| CodexErr::InvalidRequest(format!(
                    "cannot resume multi-agent v2 child {thread_id} with the current parent settings"
                )))?;
            }
            Some((Arc::clone(parent), turn.initial_environments.clone()))
        } else {
            None
        };
        if !explicit_resume
            && let Some((permissions, reviewer, requested_reviewer)) = evicted_permissions
        {
            config.permissions = permissions;
            config.approvals_reviewer = reviewer;
            config.requested_approvals_reviewer = requested_reviewer;
        }
        let developer_instructions_override =
            if explicit_resume && config.developer_instructions_explicit {
                config.developer_instructions.clone()
            } else {
                None
            };
        apply_restored_v2_agent_role(
            &mut config,
            &session_source,
            developer_instructions_override,
        )
        .await?;
        if config.multi_agent_version_override(initial_history.get_multi_agent_version())
            == Some(MultiAgentVersion::Disabled)
        {
            return Err(CodexErr::InvalidRequest(format!(
                "cannot restore persisted V2 child {thread_id} while agents are disabled"
            )));
        }
        config.service_tier = independent_service_tier.unwrap_or_else(|| self.root_service_tier());
        apply_restored_agent_model(&mut config, stored_model, stored_model_provider)?;
        config.model_reasoning_effort = stored_reasoning_effort;
        let (inherited_environments, inherited_exec_policy, client_mcp_extensions_override) =
            if let Some((parent, parent_environments)) = parent_context.as_ref() {
                let parent_config = parent.session.get_config().await;
                if !crate::exec_policy::child_uses_parent_exec_policy(&parent_config, &config) {
                    return Err(CodexErr::InvalidRequest(format!(
                        "cannot resume multi-agent v2 child {thread_id}: parent execution policy has changed; retry through the parent"
                    )));
                }
                let inherited_environments = if config.workspace_roots_explicit {
                    let explicit = explicit_workspace_environments(&config, parent_environments)?;
                    // Discard only this attempt's stale cached selection after the explicit
                    // override is prepared. Registry state is cleared after publication succeeds.
                    environment_selections = None;
                    explicit
                } else {
                    evicted_environments
                        .as_ref()
                        .unwrap_or(parent_environments)
                        .clone()
                };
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
                        let owner_environments =
                            if parent_selections.iter().any(|parent_selection| {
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
                                selection.config =
                                    EnvironmentConfigState::Ready(owner_config.clone());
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
                        if owner_environment.environment.is_remote() {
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
                    Some(inherited_environments),
                    Some(Arc::clone(&parent.session.services.exec_policy)),
                    client_mcp_extensions_override.or_else(|| Some(parent.client_mcp_extensions())),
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
                    self.inherited_exec_policy_for_source(&state, Some(&session_source), &config)
                        .await,
                    client_mcp_extensions_override,
                )
            };
        let inherited_instructions = if let Some((parent, _)) = parent_context.as_ref() {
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
        // The caller pins the exact parent's lifecycle through publication. Capture its
        // instructions alongside authority rather than resolving a second parent generation.
        let residency_slot = self
            .reserve_v2_residency_slot(&state, &config, &owner.membership, thread_id)
            .await?;
        let notification_source = session_source.clone();
        let ownership_override = if has_current_alias && session_source.is_non_root_agent() {
            // Preserve the late ownership check after environment and residency waits.
            self.require_current_agent_ownership(thread_id).await?;
            Some(crate::session::AgentSessionOwnershipOverride {
                session_id: self.session_id(),
            })
        } else {
            None
        };
        match state
            .resume_thread_with_history_with_source(ResumeThreadWithHistoryOptions {
                request_country: match captured_parent {
                    Some(parent) => parent.config_snapshot().await.request_country,
                    None => Default::default(),
                },
                registration: crate::thread_manager::ThreadRegistrationMode::Deferred,
                prompt_cache_key: parent_context.as_ref().map(|(parent, _)| {
                    parent
                        .session
                        .services
                        .model_client
                        .prompt_cache_key_policy()
                }),
                ownership_override,
                config,
                initial_history,
                agent_control: self.clone(),
                session_source,
                parent_thread_id,
                environment_selections,
                inherited_environments,
                inherited_instructions,
                inherited_exec_policy,
                required_session_id: Some(history_session_id),
                client_mcp_extensions_override,
            })
            .await
        {
            Ok(reloaded_thread) => {
                if reloaded_thread.runtime_origin
                    == crate::thread_manager::ThreadRuntimeOrigin::Existing
                {
                    return Err(CodexErr::Fatal(
                        "deferred agent restoration adopted an existing runtime".to_string(),
                    ));
                }
                let validation = self
                    .validate_loaded_v2_agent(&reloaded_thread.thread, Some(&notification_source))
                    .and_then(|_| {
                        self.validate_loaded_rollout_path(
                            &reloaded_thread.thread,
                            expected_rollout_path.as_deref(),
                        )
                    });
                if let Err(error) = validation {
                    return Err(self
                        .cleanup_unpublished_restoration(&reloaded_thread.thread, error)
                        .await);
                }
                Ok((reloaded_thread.thread, residency_slot, created_at))
            }
            Err(err) => Err(err),
        }
    }
}

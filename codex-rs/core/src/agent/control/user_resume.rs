//! Controlled restoration and explicitly authorized ownership transfer.

use super::aliases::PersistedAgentSpawn;
use super::aliases::ThreadSpawnPersistence;
use super::*;
use crate::CodexThread;
use codex_agent_graph_store::AgentAlias;
use codex_agent_graph_store::AgentAliasTransfer;
use codex_thread_store::StoredThread;
use std::collections::HashSet;

pub(super) enum ResumeAuthority {
    Recorded,
    ModelControlled,
    Controlled,
    Transfer {
        previous_session_id: Option<SessionId>,
        descendants: Vec<ThreadId>,
        authored_selector: String,
        model_authored: bool,
        task_path: Option<String>,
    },
}

impl ResumeAuthority {
    pub(super) fn persistence(self) -> ThreadSpawnPersistence {
        match self {
            Self::Recorded => ThreadSpawnPersistence::Resume,
            Self::ModelControlled | Self::Controlled => ThreadSpawnPersistence::ControlledResume,
            Self::Transfer {
                previous_session_id,
                descendants,
                authored_selector,
                task_path,
                ..
            } => ThreadSpawnPersistence::Transfer {
                expected_previous_session_id: previous_session_id,
                reserved_descendant_thread_ids: Some(descendants),
                authored_selector,
                task_path,
            },
        }
    }
}

pub(super) struct RestoredAgent {
    pub(super) thread: Arc<CodexThread>,
    pub(super) version: MultiAgentVersion,
    pub(super) persisted: PersistedAgentSpawn,
    pub(super) post_commit_warning: Option<String>,
}

pub(crate) struct UserResumeOutcome {
    pub(crate) runtime: crate::agent::UserAgentRuntime,
    pub(crate) alias: Option<AgentAlias>,
    pub(crate) transfer: Option<AgentAliasTransfer>,
    pub(crate) post_commit_warning: Option<String>,
}

pub(crate) struct AgentAdoptionResult {
    pub(crate) task_path: Option<String>,
    pub(crate) task_path_mapping: Vec<codex_agent_graph_store::AgentTaskPathMapping>,
}

/// The explicit ownership transfer and assignment requested by a resume caller.
pub(crate) struct AgentAdoptionRequest {
    pub(crate) previous_session_id: Option<SessionId>,
    pub(crate) authored_selector: String,
    pub(crate) task: Option<String>,
}

impl LocalAgentControl {
    /// Model-authored transfer retains the autonomous new-edge depth budget.
    pub(crate) async fn resume_agent_from_rollout_adopting(
        &self,
        config: Config,
        thread_id: ThreadId,
        source: SessionSource,
        policy: ResponseObservationPolicy,
        adoption: AgentAdoptionRequest,
    ) -> CodexResult<(Arc<CodexThread>, AgentAdoptionResult)> {
        let AgentAdoptionRequest {
            previous_session_id,
            authored_selector,
            task,
        } = adoption;
        if thread_spawn_depth(&source).is_some_and(|depth| depth > config.agent_max_depth) {
            return Err(CodexErr::InvalidRequest(
                "agent adoption exceeds the model delegation depth limit".into(),
            ));
        }
        if ThreadId::from_string(
            authored_selector
                .strip_prefix("id:")
                .unwrap_or(&authored_selector),
        )
        .ok()
            != Some(thread_id)
        {
            return Err(CodexErr::InvalidRequest(
                "adoption requires the target's canonical UUID".into(),
            ));
        }
        let task_path = match task {
            Some(task) => Some(
                self.resolve_new_agent_task_path(
                    source.parent_thread_id().ok_or_else(|| {
                        CodexErr::InvalidRequest("adoption requires a source agent".into())
                    })?,
                    &task,
                )
                .await?,
            ),
            None => None,
        };
        self.prepare_live_root_adoption(thread_id).await?;
        let result = self
            .resume_with_observation(
                config,
                thread_id,
                source,
                policy,
                ResumeAuthority::Transfer {
                    previous_session_id,
                    descendants: Vec::new(),
                    authored_selector,
                    model_authored: true,
                    task_path,
                },
            )
            .await?;
        if let Some(warning) = result.post_commit_warning {
            return Err(CodexErr::Fatal(warning));
        }
        let thread = result
            .runtime
            .upgrade()
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        let adoption = AgentAdoptionResult {
            task_path: result.alias.and_then(|alias| alias.task_path),
            task_path_mapping: match result.transfer {
                Some(AgentAliasTransfer::Transferred {
                    task_path_mapping, ..
                }) => task_path_mapping,
                Some(AgentAliasTransfer::AlreadyOwned { .. }) | None => Vec::new(),
            },
        };
        Ok((thread, adoption))
    }
    pub(crate) async fn resume_user_agent_from_rollout(
        &self,
        config: Config,
        thread_id: ThreadId,
        observer_source: SessionSource,
        policy: ResponseObservationPolicy,
    ) -> CodexResult<UserResumeOutcome> {
        self.resume_with_observation(
            config,
            thread_id,
            observer_source,
            policy,
            ResumeAuthority::Controlled,
        )
        .await
    }

    pub(crate) async fn resume_user_agent_from_rollout_adopting(
        &self,
        config: Config,
        thread_id: ThreadId,
        observer_source: SessionSource,
        policy: ResponseObservationPolicy,
        adoption: AgentAdoptionRequest,
    ) -> CodexResult<UserResumeOutcome> {
        let AgentAdoptionRequest {
            previous_session_id,
            authored_selector,
            task,
        } = adoption;
        if ThreadId::from_string(
            authored_selector
                .strip_prefix("id:")
                .unwrap_or(&authored_selector),
        )
        .ok()
            != Some(thread_id)
        {
            return Err(CodexErr::InvalidRequest(
                "adoption requires the target's canonical UUID".into(),
            ));
        }
        let task_path = match task {
            Some(task) => Some(
                self.resolve_new_agent_task_path(
                    observer_source.parent_thread_id().ok_or_else(|| {
                        CodexErr::InvalidRequest("adoption requires a source agent".into())
                    })?,
                    &task,
                )
                .await?,
            ),
            None => None,
        };
        self.prepare_live_root_adoption(thread_id).await?;
        self.resume_with_observation(
            config,
            thread_id,
            observer_source,
            policy,
            ResumeAuthority::Transfer {
                previous_session_id,
                descendants: Vec::new(),
                authored_selector,
                model_authored: false,
                task_path,
            },
        )
        .await
    }

    async fn resume_with_observation(
        &self,
        config: Config,
        thread_id: ThreadId,
        observer_source: SessionSource,
        policy: ResponseObservationPolicy,
        mut authority: ResumeAuthority,
    ) -> CodexResult<UserResumeOutcome> {
        let membership = self.runtime.admit_start()?;
        let control = self.clone();
        tokio::spawn(async move {
            let _membership = membership;
            let state = control.runtime.upgrade()?;
            let guard = state.agent_lifecycle_lock(thread_id).lock_owned().await;
            state.check_restoration_fence(thread_id)?;
            if state.get_thread(thread_id).await.is_ok() {
                return Err(CodexErr::InvalidRequest(
                    "target became live before resume".into(),
                ));
            }
            let mut descendant_guards = Vec::new();
            let mut writers = None;
            let mut source_admissions = Vec::new();
            let mut transferred_threads = Vec::new();
            let source = match &mut authority {
                ResumeAuthority::Recorded
                | ResumeAuthority::ModelControlled
                | ResumeAuthority::Controlled => {
                    control.require_current_agent_ownership(thread_id).await?;
                    control
                        .canonical_controlled_resume_source(thread_id, observer_source.clone())
                        .await?
                }
                ResumeAuthority::Transfer { descendants, .. } => {
                    let graph = state
                        .agent_graph_store()
                        .filter(|graph| graph.supports_agent_aliases())
                        .ok_or_else(|| {
                            CodexErr::UnsupportedOperation(
                                "adoption requires durable aliases".into(),
                            )
                        })?;
                    *descendants = graph
                        .list_thread_spawn_descendants(thread_id, /*status_filter*/ None)
                        .await
                        .map_err(|error| CodexErr::Fatal(error.to_string()))?;
                    descendants.sort_by_key(ToString::to_string);
                    descendants.dedup();
                    if descendants.contains(&thread_id)
                        || observer_source
                            .parent_thread_id()
                            .is_some_and(|id| id == thread_id || descendants.contains(&id))
                    {
                        return Err(CodexErr::InvalidRequest(
                            "cannot adopt a thread beneath its own subtree".into(),
                        ));
                    }
                    for descendant in descendants.iter().copied() {
                        descendant_guards.push(
                            state
                                .agent_lifecycle_lock(descendant)
                                .try_lock_owned()
                                .map_err(|_| {
                                    CodexErr::InvalidRequest("adoption subtree is busy".into())
                                })?,
                        );
                        if state.get_thread(descendant).await.is_ok() {
                            return Err(CodexErr::InvalidRequest(format!(
                                "close live descendant {descendant} before adoption"
                            )));
                        }
                    }
                    writers = Some(state.reserve_thread_writers(descendants.clone()).await?);
                    transferred_threads = std::iter::once(thread_id)
                        .chain(descendants.iter().copied())
                        .collect();
                    source_admissions = state
                        .agent_turn_queue
                        .acquire_source_admissions(transferred_threads.iter().copied())
                        .await;
                    observer_source.clone()
                }
            };
            let root_depth = thread_spawn_depth(&source).unwrap_or(0);
            // Target startup acquires its writer. Descendant reservations stay held through
            // the alias transaction's exact-membership CAS and runtime publication.
            let restored = control
                .resume_single_agent_from_rollout_unlocked(
                    config.clone(),
                    thread_id,
                    source,
                    control.session_id(),
                    /*initial_history_override*/ None,
                    /*client_mcp_extensions_override*/ None,
                    /*expected_parent*/ None,
                    authority,
                )
                .await?;
            state
                .agent_turn_queue
                .cancel_for_threads(transferred_threads);
            drop(source_admissions);
            drop(writers);
            drop(descendant_guards);
            drop(guard);
            let mut warning = restored.post_commit_warning;
            if warning.is_none()
                && let Err(error) = control
                    .restore_open_agent_descendants(
                        &config,
                        &restored.thread,
                        root_depth,
                        restored.version,
                    )
                    .await
            {
                warning = Some(format!(
                    "agent resumed, but descendant restoration failed: {error}"
                ));
            }
            if warning.is_none() && policy.final_response() != FinalResponseObservation::None {
                let observed = restored.thread.agent_status().await;
                if let Err(error) = control
                    .ensure_durable_completion_watcher(
                        Arc::clone(&restored.thread),
                        observer_source,
                        policy,
                        observed,
                        /*task_preview*/ None,
                    )
                    .await
                {
                    if matches!(
                        restored.persisted.transfer,
                        Some(AgentAliasTransfer::Transferred { .. })
                    ) {
                        warning = Some(format!(
                            "ownership transferred, but response observation failed: {error}"
                        ));
                    } else {
                        return Err(error);
                    }
                }
            }
            Ok(UserResumeOutcome {
                runtime: crate::agent::UserAgentRuntime::capture(&restored.thread),
                alias: restored.persisted.alias,
                transfer: restored.persisted.transfer,
                post_commit_warning: warning,
            })
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("user resume worker failed: {error}")))?
    }

    pub(crate) async fn resume_agent_from_rollout_with_user_input(
        &self,
        config: Config,
        thread_id: ThreadId,
        source: SessionSource,
        admission: ResumeUserInputAdmission,
    ) -> CodexResult<ResponseObservationSubmission> {
        let membership = self.runtime.admit_start()?;
        let control = self.clone();
        tokio::spawn(async move {
            let _membership = membership;
            let state = control.runtime.upgrade()?;
            let guard = state.agent_lifecycle_lock(thread_id).lock_owned().await;
            control.require_current_agent_ownership(thread_id).await?;
            let source = control
                .canonical_controlled_resume_source(thread_id, source)
                .await?;
            let root_depth = thread_spawn_depth(&source).unwrap_or(0);
            let restored = control
                .resume_single_agent_from_rollout_unlocked(
                    config.clone(),
                    thread_id,
                    source,
                    control.session_id(),
                    /*initial_history_override*/ None,
                    /*client_mcp_extensions_override*/ None,
                    /*expected_parent*/ None,
                    ResumeAuthority::Controlled,
                )
                .await?;
            // No NextTurn policy was installed: this one exact admission owns its cursor.
            let mut submission = control
                .submit_user_input_to_thread_locked(&restored.thread, admission)
                .await?;
            drop(guard);
            if let Err(error) = control
                .restore_open_agent_descendants(
                    &config,
                    &restored.thread,
                    root_depth,
                    restored.version,
                )
                .await
            {
                let warning = format!(
                    "input was enqueued; descendant restoration failed: {error}; do not resend"
                );
                submission.post_admission_warning = Some(match submission.post_admission_warning {
                    Some(existing) => format!("{existing}; {warning}"),
                    None => warning,
                });
            }
            Ok(submission)
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!("user resume/input worker failed: {error}")))?
    }

    /// Preserve durable topology; the supplied source denotes an observer, never a new parent.
    pub(crate) async fn canonical_controlled_resume_source(
        &self,
        thread_id: ThreadId,
        fallback: SessionSource,
    ) -> CodexResult<SessionSource> {
        let state = self.runtime.upgrade()?;
        let stored = state
            .read_stored_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        self.canonical_controlled_resume_source_with_record(
            stored, fallback, /*recorded_version*/ None,
        )
        .await
    }

    pub(crate) async fn canonical_controlled_resume_source_with_record(
        &self,
        stored: StoredThread,
        fallback: SessionSource,
        recorded_version: Option<MultiAgentVersion>,
    ) -> CodexResult<SessionSource> {
        let state = self.runtime.upgrade()?;
        let thread_id = stored.thread_id;
        if thread_id == ThreadId::from(self.session_id()) {
            return Ok(stored.source);
        }
        let Some(graph) = state.agent_graph_store() else {
            return Ok(stored.source);
        };
        let graph_parent_id = graph
            .find_thread_spawn_parent(thread_id)
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        if recorded_version.is_some()
            && (graph_parent_id.is_none() || graph_parent_id != stored.source.parent_thread_id())
        {
            return Err(CodexErr::InvalidRequest(format!(
                "legacy resume parent for {thread_id} does not match the assigned parent"
            )));
        }
        let parent_id = graph_parent_id
            .or(stored.parent_thread_id)
            .or_else(|| stored.source.parent_thread_id())
            .ok_or_else(|| {
                CodexErr::InvalidRequest("controlled child has no recorded parent".into())
            })?;
        let mut ancestor = parent_id;
        let mut seen = HashSet::from([thread_id]);
        let mut depth = 1i32;
        while ancestor != ThreadId::from(self.session_id()) {
            if !seen.insert(ancestor) {
                return Err(CodexErr::InvalidRequest(
                    "cyclic controlled ancestry".into(),
                ));
            }
            ancestor = graph
                .find_thread_spawn_parent(ancestor)
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?
                .ok_or_else(|| {
                    CodexErr::InvalidRequest("controlled ancestry does not reach Main".into())
                })?;
            depth = depth
                .checked_add(1)
                .ok_or_else(|| CodexErr::InvalidRequest("agent depth overflow".into()))?;
        }
        if matches!(
            &stored.source,
            SessionSource::SubAgent(
                SubAgentSource::Review
                    | SubAgentSource::Compact
                    | SubAgentSource::MemoryConsolidation
                    | SubAgentSource::Other(_)
            )
        ) {
            // An ownership edge does not turn a saved specialized session into a
            // worker spawn. Keep its isolation and request metadata after validating
            // the same canonical ancestry required for every controlled child.
            return Ok(stored.source);
        }
        let alias = self.current_agent_alias(thread_id).await?;
        let parent_path = self
            .get_agent_metadata(parent_id)
            .and_then(|metadata| metadata.agent_path);
        let old_path = stored.source.get_agent_path();
        let needs_v2_path = if parent_path.is_some() && old_path.is_none() {
            if let Some(version) = recorded_version {
                version == MultiAgentVersion::V2
            } else {
                let history = state
                    .load_agent_model_context(thread_id, stored.history_mode)
                    .await?
                    .ok_or(CodexErr::ThreadNotFound(thread_id))?;
                let history = InitialHistory::Resumed(ResumedHistory {
                    history_revision: history.revision,
                    conversation_id: thread_id,
                    history: Arc::new(history.items),
                    rollout_path: stored.rollout_path.clone(),
                });
                history.get_multi_agent_version() == Some(MultiAgentVersion::V2)
            }
        } else {
            false
        };
        let agent_path = match (parent_path, old_path) {
            (Some(parent), Some(old)) => {
                Some(parent.join(old.name()).map_err(CodexErr::InvalidRequest)?)
            }
            (Some(parent), None) if needs_v2_path => Some(
                parent
                    .join(&format!("agent_{thread_id}").replace('-', "_"))
                    .map_err(CodexErr::InvalidRequest)?,
            ),
            (_, path) => path,
        };
        let agent_role = stored.agent_role.or_else(|| fallback.get_agent_role());
        Ok(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: parent_id,
            depth,
            agent_path,
            agent_nickname: alias
                .and_then(|alias| alias.nickname)
                .or(stored.agent_nickname),
            agent_role,
        }))
    }
}

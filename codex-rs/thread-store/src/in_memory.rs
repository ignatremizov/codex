use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionContextWindow;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_rollout::RolloutItem;
use codex_rollout::into_persisted_rollout_items;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::AppendThreadItemsParams;
use crate::ArchiveThreadParams;
use crate::CreateThreadParams;
use crate::DeleteThreadParams;
use crate::ListThreadsParams;
use crate::LoadThreadHistoryParams;
use crate::MoveThreadToSectionParams;
use crate::PersistContext;
use crate::ReadThreadByRolloutPathParams;
use crate::ReadThreadParams;
use crate::ResumeThreadParams;
use crate::StoredModelContext;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadMetadataPatch;
use crate::ThreadPage;
use crate::ThreadRelationFilter;
use crate::ThreadSortKey;
use crate::ThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreFuture;
use crate::ThreadStoreResult;
use crate::UpdateThreadMetadataParams;
use crate::error::reject_paginated_history_mode;

static IN_MEMORY_THREAD_STORES: OnceLock<Mutex<HashMap<String, Arc<InMemoryThreadStore>>>> =
    OnceLock::new();

#[path = "in_memory_completion.rs"]
mod completion;

#[path = "in_memory_deletion.rs"]
mod deletion;

#[cfg(test)]
#[path = "in_memory_completion_tests.rs"]
mod completion_tests;

fn stores() -> &'static Mutex<HashMap<String, Arc<InMemoryThreadStore>>> {
    IN_MEMORY_THREAD_STORES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ItemSortKey;
    use crate::ListItemsParams;
    use crate::ListTurnsParams;
    use crate::SortDirection;
    use crate::StoredTurnItemsView;
    use crate::ThreadPersistenceMetadata;
    use crate::ThreadSortKey;
    use codex_protocol::ContextWindowId;
    use codex_protocol::models::BaseInstructions;
    use codex_protocol::protocol::SessionSource;

    #[tokio::test]
    async fn deletion_cleans_associated_sqlite_and_shared_memory()
    -> Result<(), Box<dyn std::error::Error>> {
        use codex_utils_absolute_path::test_support::PathExt;
        use pretty_assertions::assert_eq;

        let home = tempfile::TempDir::new()?;
        let state_db = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            "test".to_string(),
        )
        .await?;
        let shared = InMemoryThreadStore::default();
        let store = shared.with_state_db(Some(state_db.clone()));
        let thread_id = ThreadId::new();
        shared
            .create_thread(create_thread_params(thread_id, ThreadHistoryMode::Legacy))
            .await?;
        let metadata = codex_state::ThreadMetadataBuilder::new(
            thread_id,
            home.path().join("thread.jsonl"),
            Utc::now(),
            SessionSource::Cli,
        )
        .build("test");
        state_db.upsert_thread(&metadata).await?;

        store
            .delete_thread(DeleteThreadParams { thread_id })
            .await?;

        assert_eq!(state_db.get_thread(thread_id).await?, None);
        assert!(!shared.state.lock().await.histories.contains_key(&thread_id));
        Ok(())
    }

    #[tokio::test]
    async fn default_turn_pagination_methods_return_unsupported() {
        let store = InMemoryThreadStore::default();
        let thread_id = ThreadId::default();

        let turns_err = store
            .list_turns(ListTurnsParams {
                thread_id,
                include_archived: true,
                cursor: None,
                page_size: 10,
                sort_direction: SortDirection::Asc,
                items_view: StoredTurnItemsView::Summary,
            })
            .await
            .expect_err("default list_turns should be unsupported");
        assert!(matches!(
            turns_err,
            ThreadStoreError::Unsupported {
                operation: "list_turns"
            }
        ));

        let items_err = store
            .list_items(ListItemsParams {
                item_ids: None,
                thread_id,
                turn_id: None,
                include_archived: true,
                position: None,
                page_size: 10,
                sort_direction: SortDirection::Asc,
                sort_key: ItemSortKey::CreatedAtOrdinal,
                after_updated_at_ordinal: None,
                before_updated_at_ordinal: None,
            })
            .await
            .expect_err("default list_items should be unsupported");
        assert!(matches!(
            items_err,
            ThreadStoreError::Unsupported {
                operation: "list_items"
            }
        ));
    }

    #[tokio::test]
    async fn list_threads_filters_by_spawn_relationship() {
        let store = InMemoryThreadStore::default();
        let parent_thread_id = ThreadId::default();
        let child_thread_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000001").expect("valid thread id");
        let unrelated_thread_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000002").expect("valid thread id");
        let grandchild_thread_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000003").expect("valid thread id");

        for (thread_id, parent_thread_id) in [
            (child_thread_id, Some(parent_thread_id)),
            (unrelated_thread_id, None),
            (grandchild_thread_id, Some(child_thread_id)),
        ] {
            store
                .create_thread(CreateThreadParams {
                    attached_thread: false,
                    creator_user_id: None,
                    creator_account_id: None,
                    session_id: thread_id.into(),
                    thread_id,
                    extra_config: None,
                    forked_from_id: None,
                    parent_thread_id,
                    source: SessionSource::Exec,
                    thread_source: None,
                    originator: "test_originator".to_string(),
                    base_instructions: BaseInstructions::default(),
                    dynamic_tools: Vec::new(),
                    selected_capability_roots: Vec::new(),
                    multi_agent_version: None,
                    history_mode: ThreadHistoryMode::Legacy,
                    history_base: None,
                    last_inherited_turn_id: None,
                    inherited_history_visibility: Default::default(),
                    subagent_history_start_ordinal: None,
                    initial_window_id: ContextWindowId::new_uuid_v7(),
                    runtime_workspace_roots: None,
                    metadata: ThreadPersistenceMetadata {
                        cwd: None,
                        model_provider: "test-provider".to_string(),
                        memory_mode: ThreadMemoryMode::Enabled,
                    },
                })
                .await
                .expect("create thread");
        }

        store
            .move_thread_to_section(MoveThreadToSectionParams {
                thread_id: grandchild_thread_id,
                section: Some(codex_state::PINNED_THREAD_SECTION_ID.to_string()),
                before_thread_id: None,
            })
            .await
            .expect("pin grandchild thread");

        let page = ThreadStore::list_threads(
            &store,
            ListThreadsParams {
                included_thread_ids: None,
                page_size: 10,
                cursor: None,
                sort_key: ThreadSortKey::CreatedAt,
                sort_direction: SortDirection::Desc,
                allowed_sources: Vec::new(),
                model_providers: None,
                cwd_filters: None,
                section: None,
                project_id: None,
                archived: false,
                search_term: None,
                relation_filter: Some(ThreadRelationFilter::DirectChildrenOf(parent_thread_id)),
                use_state_db_only: false,
            },
        )
        .await
        .expect("list child threads");

        assert_eq!(
            page.items
                .into_iter()
                .map(|item| item.thread_id)
                .collect::<Vec<_>>(),
            vec![child_thread_id]
        );

        let page = ThreadStore::list_threads(
            &store,
            ListThreadsParams {
                included_thread_ids: None,
                page_size: 10,
                cursor: None,
                sort_key: ThreadSortKey::CreatedAt,
                sort_direction: SortDirection::Desc,
                allowed_sources: Vec::new(),
                model_providers: None,
                cwd_filters: None,
                section: None,
                project_id: None,
                archived: false,
                search_term: None,
                relation_filter: Some(ThreadRelationFilter::DescendantsOf(parent_thread_id)),
                use_state_db_only: false,
            },
        )
        .await
        .expect("list descendant threads");

        assert_eq!(
            page.items
                .into_iter()
                .map(|item| item.thread_id)
                .collect::<HashSet<_>>(),
            HashSet::from([child_thread_id, grandchild_thread_id])
        );

        let page = ThreadStore::list_threads(
            &store,
            ListThreadsParams {
                included_thread_ids: None,
                page_size: 10,
                cursor: None,
                sort_key: ThreadSortKey::CreatedAt,
                sort_direction: SortDirection::Desc,
                allowed_sources: Vec::new(),
                model_providers: None,
                cwd_filters: None,
                section: Some(Some(codex_state::PINNED_THREAD_SECTION_ID.to_string())),
                project_id: None,
                archived: false,
                search_term: None,
                relation_filter: Some(ThreadRelationFilter::DescendantsOf(parent_thread_id)),
                use_state_db_only: false,
            },
        )
        .await
        .expect("list pinned descendant threads");

        assert_eq!(
            page.items
                .into_iter()
                .map(|item| item.thread_id)
                .collect::<Vec<_>>(),
            vec![grandchild_thread_id]
        );

        let page = ThreadStore::list_threads(
            &store,
            ListThreadsParams {
                included_thread_ids: None,
                page_size: 10,
                cursor: None,
                sort_key: ThreadSortKey::CreatedAt,
                sort_direction: SortDirection::Desc,
                allowed_sources: Vec::new(),
                model_providers: None,
                cwd_filters: None,
                section: Some(None),
                project_id: None,
                archived: false,
                search_term: None,
                relation_filter: Some(ThreadRelationFilter::DescendantsOf(parent_thread_id)),
                use_state_db_only: false,
            },
        )
        .await
        .expect("list unsectioned descendant threads");

        assert_eq!(
            page.items
                .into_iter()
                .map(|item| item.thread_id)
                .collect::<Vec<_>>(),
            vec![child_thread_id]
        );
    }

    #[tokio::test]
    async fn paginated_threads_allow_metadata_reads_and_resume_but_reject_legacy_history_paths() {
        let store = InMemoryThreadStore::default();
        let thread_id = ThreadId::default();
        let rollout_path = PathBuf::from("/tmp/paginated-thread.jsonl");

        store
            .create_thread(create_thread_params(
                thread_id,
                ThreadHistoryMode::Paginated,
            ))
            .await
            .expect("create paginated thread");
        store
            .resume_thread(ResumeThreadParams {
                history_revision: None,
                thread_id,
                rollout_path: Some(rollout_path.clone()),
                history: None,
                include_archived: false,
                metadata: thread_metadata(),
            })
            .await
            .expect("register rollout path");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("metadata read");
        assert_eq!(thread.history_mode, ThreadHistoryMode::Paginated);
        assert!(thread.history.is_none());

        let meta = store
            .read_session_meta(LoadThreadHistoryParams {
                thread_id,
                include_archived: false,
            })
            .await
            .expect("canonical metadata without a legacy history read");
        assert_eq!(
            (meta.id, meta.history_mode),
            (thread_id, ThreadHistoryMode::Paginated)
        );

        let thread = store
            .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                rollout_path,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("metadata path read");
        assert_eq!(thread.history_mode, ThreadHistoryMode::Paginated);
        assert!(thread.history.is_none());

        assert_paginated_threads_unsupported(
            store
                .read_thread(ReadThreadParams {
                    thread_id,
                    include_archived: false,
                    include_history: true,
                })
                .await
                .expect_err("full history read should fail"),
        );
        assert_paginated_threads_unsupported(
            store
                .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                    rollout_path: PathBuf::from("/tmp/paginated-thread.jsonl"),
                    include_archived: false,
                    include_history: true,
                })
                .await
                .expect_err("full history path read should fail"),
        );
        assert_paginated_threads_unsupported(
            store
                .load_history(LoadThreadHistoryParams {
                    thread_id,
                    include_archived: false,
                })
                .await
                .expect_err("history load should fail"),
        );
        store
            .resume_thread(ResumeThreadParams {
                history_revision: None,
                thread_id,
                rollout_path: None,
                history: None,
                include_archived: false,
                metadata: thread_metadata(),
            })
            .await
            .expect("resume should succeed");
    }

    #[tokio::test]
    async fn metadata_update_returns_the_materialized_thread() {
        let store = InMemoryThreadStore::default();
        let thread_id = ThreadId::default();
        store
            .create_thread(create_thread_params(thread_id, ThreadHistoryMode::Legacy))
            .await
            .expect("create thread");

        let updated = ThreadStore::update_thread_metadata(
            &store,
            UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("renamed".to_string())),
                    ..Default::default()
                },
                include_archived: false,
            },
        )
        .await
        .expect("update metadata");
        let updated = updated.expect("in-memory store returns updated thread");
        assert_eq!(updated.thread_id, thread_id);
        assert_eq!(updated.name.as_deref(), Some("renamed"));
    }

    pub(super) fn create_thread_params(
        thread_id: ThreadId,
        history_mode: ThreadHistoryMode,
    ) -> CreateThreadParams {
        CreateThreadParams {
            attached_thread: false,
            creator_user_id: None,
            creator_account_id: None,
            session_id: thread_id.into(),
            thread_id,
            extra_config: None,
            forked_from_id: None,
            parent_thread_id: None,
            source: SessionSource::Exec,
            thread_source: None,
            originator: "test_originator".to_string(),
            base_instructions: BaseInstructions::default(),
            dynamic_tools: Vec::new(),
            selected_capability_roots: Vec::new(),
            multi_agent_version: None,
            history_mode,
            history_base: None,
            last_inherited_turn_id: None,
            inherited_history_visibility: Default::default(),
            subagent_history_start_ordinal: None,
            initial_window_id: ContextWindowId::new_uuid_v7(),
            runtime_workspace_roots: None,
            metadata: thread_metadata(),
        }
    }

    fn thread_metadata() -> ThreadPersistenceMetadata {
        ThreadPersistenceMetadata {
            cwd: None,
            model_provider: "test-provider".to_string(),
            memory_mode: ThreadMemoryMode::Enabled,
        }
    }

    fn assert_paginated_threads_unsupported(err: ThreadStoreError) {
        assert!(matches!(
            err,
            ThreadStoreError::Unsupported {
                operation: "paginated_threads"
            }
        ));
    }
}

fn stores_guard() -> MutexGuard<'static, HashMap<String, Arc<InMemoryThreadStore>>> {
    match stores().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Recorded call counts for [`InMemoryThreadStore`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InMemoryThreadStoreCalls {
    pub create_thread: usize,
    pub resume_thread: usize,
    pub append_items: usize,
    pub append_completion_items_and_flush: usize,
    pub load_sub_agent_completion_context_item: usize,
    pub load_sub_agent_completion_presentation: usize,
    pub persist_thread: usize,
    pub flush_thread: usize,
    pub shutdown_thread: usize,
    pub discard_thread: usize,
    pub load_history: usize,
    pub load_latest_model_context: usize,
    pub read_thread: usize,
    pub read_thread_with_history: usize,
    pub read_thread_by_rollout_path: usize,
    pub list_threads: usize,
    pub update_thread_metadata: usize,
    pub archive_thread: usize,
    pub unarchive_thread: usize,
    pub delete_thread: usize,
}

/// Operation that the in-memory store should fail once for recovery-path tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InMemoryThreadStoreFailure {
    /// Reject the next ordinary canonical append before its payload is stored.
    HistoryAppend,
    /// Lose the acknowledgment of the next ordinary append-and-flush after storing its payload.
    HistoryFlush,
    SubAgentCompletionAppend,
    SubAgentCompletionPrefix,
    SubAgentCompletionPresentationFlush,
    ThreadMetadataUpdate,
    CompactedMediaRepairAppend,
    CompactedMediaRepairFlush,
    ThreadRollbackAppend,
    ThreadRollbackFlush,
    ThreadRollbackVerificationRead,
    ThreadRollbackResponseRead,
    ThreadShutdown,
    ThreadDiscard,
}

impl InMemoryThreadStoreFailure {
    fn operation(self) -> &'static str {
        match self {
            Self::HistoryAppend => "history append",
            Self::HistoryFlush => "history flush acknowledgment",
            Self::SubAgentCompletionAppend => "subagent completion append",
            Self::SubAgentCompletionPrefix => "subagent completion prefix",
            Self::SubAgentCompletionPresentationFlush => "subagent completion presentation flush",
            Self::ThreadMetadataUpdate => "thread metadata update",
            Self::CompactedMediaRepairAppend => "compacted-media repair append",
            Self::CompactedMediaRepairFlush => "compacted-media repair flush",
            Self::ThreadRollbackAppend => "thread rollback append",
            Self::ThreadRollbackFlush => "thread rollback flush",
            Self::ThreadRollbackVerificationRead => "thread rollback verification read",
            Self::ThreadRollbackResponseRead => "thread rollback response read",
            Self::ThreadShutdown => "thread shutdown",
            Self::ThreadDiscard => "thread discard",
        }
    }
}

#[derive(Clone, Copy)]
enum InMemoryAppendDurability {
    Queued,
    Flushed,
}

/// In-memory [`ThreadStore`] implementation for tests and debug configs.
///
/// Test and debug configs can select this store by id, letting tests exercise
/// config-driven non-local persistence without requiring the real remote gRPC
/// service.
#[derive(Default)]
pub struct InMemoryThreadStore {
    state: Arc<tokio::sync::Mutex<InMemoryThreadStoreState>>,
    mailbox: Arc<tokio::sync::Mutex<crate::in_memory_mailbox::InMemoryMailbox>>,
    omit_metadata_update_result: Arc<AtomicBool>,
    model_ids: Arc<codex_state::MemoryModelIdStore>,
    state_db: Option<codex_rollout::StateDbHandle>,
}

#[derive(Default)]
struct InMemoryThreadStoreState {
    calls: InMemoryThreadStoreCalls,
    repeated_list_threads_cursor: Option<String>,
    created_threads: HashMap<ThreadId, CreateThreadParams>,
    histories: HashMap<ThreadId, Vec<RolloutItem>>,
    metadata_updates: HashMap<ThreadId, ThreadMetadataPatch>,
    sections: HashMap<ThreadId, String>,
    section_positions: HashMap<ThreadId, i64>,
    section_entered_at: HashMap<ThreadId, DateTime<Utc>>,
    names: HashMap<ThreadId, Option<String>>,
    rollout_paths: HashMap<PathBuf, ThreadId>,
    fail_next_operation: Option<InMemoryThreadStoreFailure>,
    observation_barrier_failure: Option<(usize, InMemoryThreadStoreFailure)>,
    compacted_media_repair_flush_rollback: Option<(ThreadId, usize)>,
    fail_next_rollback_verification_read: bool,
    fail_next_rollback_response_read: bool,
}

impl InMemoryThreadStore {
    /// Returns the store associated with `id`, creating it if needed.
    pub fn for_id(id: impl Into<String>) -> Arc<Self> {
        let id = id.into();
        let mut stores = stores_guard();
        stores
            .entry(id)
            .or_insert_with(|| Arc::new(Self::default()))
            .clone()
    }

    /// Shares this debug store's thread data while owning cleanup of the caller's SQLite state.
    pub fn with_state_db(&self, state_db: Option<codex_rollout::StateDbHandle>) -> Self {
        Self {
            state: Arc::clone(&self.state),
            mailbox: Arc::clone(&self.mailbox),
            omit_metadata_update_result: Arc::clone(&self.omit_metadata_update_result),
            model_ids: Arc::clone(&self.model_ids),
            state_db,
        }
    }

    /// Removes a shared in-memory store for `id`.
    pub fn remove_id(id: &str) -> Option<Arc<Self>> {
        stores_guard().remove(id)
    }

    /// Returns the calls observed by this store.
    pub async fn calls(&self) -> InMemoryThreadStoreCalls {
        self.state.lock().await.calls.clone()
    }

    /// Returns the parameters used to create `thread_id`.
    pub async fn created_thread_params(&self, thread_id: ThreadId) -> Option<CreateThreadParams> {
        self.state
            .lock()
            .await
            .created_threads
            .get(&thread_id)
            .cloned()
    }

    /// Makes every thread-list page return the same cursor for public API error-path tests.
    pub async fn repeat_list_threads_cursor_for_testing(&self, cursor: impl Into<String>) {
        self.state.lock().await.repeated_list_threads_cursor = Some(cursor.into());
    }

    /// Makes metadata updates apply normally while returning no materialized thread.
    pub fn omit_metadata_update_result_for_testing(&self) {
        self.omit_metadata_update_result
            .store(true, Ordering::Relaxed);
    }

    /// Makes the next matching operation return an injected internal error.
    pub async fn fail_next_operation(&self, operation: InMemoryThreadStoreFailure) {
        self.state.lock().await.fail_next_operation = Some(operation);
    }

    /// Fails one canonical observation barrier after the specified successful barriers.
    /// Ordinary appends and other completion writes do not consume this schedule.
    pub async fn fail_observation_barrier_after(
        &self,
        successful_barriers: usize,
        failure: InMemoryThreadStoreFailure,
    ) {
        self.state.lock().await.observation_barrier_failure = Some((successful_barriers, failure));
    }

    async fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreResult<()> {
        let mut state = self.state.lock().await;
        state.calls.create_thread += 1;
        let session_meta = SessionMeta {
            attached_thread: params.attached_thread,
            session_id: params.session_id,
            id: params.thread_id,
            forked_from_id: params.forked_from_id,
            parent_thread_id: params.parent_thread_id,
            cwd: params.metadata.cwd.clone().unwrap_or_default(),
            runtime_workspace_roots: params
                .runtime_workspace_roots
                .as_ref()
                .map(|roots| roots.iter().map(AbsolutePathBuf::to_path_buf).collect()),
            agent_nickname: params.source.get_nickname(),
            agent_role: params.source.get_agent_role(),
            agent_path: params.source.get_agent_path().map(Into::into),
            originator: params.originator.clone(),
            creator_user_id: params.creator_user_id.clone(),
            creator_account_id: params.creator_account_id.clone(),
            source: params.source.clone(),
            thread_source: params.thread_source.clone(),
            model_provider: Some(params.metadata.model_provider.clone()),
            base_instructions: Some(params.base_instructions.clone()),
            dynamic_tools: (!params.dynamic_tools.is_empty()).then(|| params.dynamic_tools.clone()),
            selected_capability_roots: params.selected_capability_roots.clone(),
            memory_mode: matches!(params.metadata.memory_mode, ThreadMemoryMode::Disabled)
                .then_some("disabled".to_string()),
            history_mode: params.history_mode,
            history_base: params.history_base,
            subagent_history_start_ordinal: params.subagent_history_start_ordinal,
            multi_agent_version: params.multi_agent_version,
            context_window: Some(SessionContextWindow::new(params.initial_window_id.clone())),
            ..SessionMeta::default()
        };
        state
            .histories
            .entry(params.thread_id)
            .or_default()
            .push(RolloutItem::SessionMeta(Box::new(SessionMetaLine {
                meta: session_meta,
                git: None,
            })));
        state.created_threads.insert(params.thread_id, params);
        Ok(())
    }

    async fn resume_thread(
        &self,
        params: ResumeThreadParams,
    ) -> ThreadStoreResult<Arc<Vec<RolloutItem>>> {
        let mut state = self.state.lock().await;
        state.calls.resume_thread += 1;
        if let Some(history) = params.history {
            if matches!(
                history.first(),
                Some(RolloutItem::SessionMeta(meta)) if meta.meta.id == params.thread_id
            ) {
                state
                    .histories
                    .entry(params.thread_id)
                    .or_insert_with(|| Arc::unwrap_or_clone(history));
            } else {
                state
                    .histories
                    .insert(params.thread_id, Arc::unwrap_or_clone(history));
            }
        } else {
            state.histories.entry(params.thread_id).or_default();
        }
        if let Some(rollout_path) = params.rollout_path {
            state.rollout_paths.insert(rollout_path, params.thread_id);
        }
        Ok(Arc::new(state.histories[&params.thread_id].clone()))
    }

    async fn append_items_with_durability(
        &self,
        params: AppendThreadItemsParams,
        durability: InMemoryAppendDurability,
    ) -> ThreadStoreResult<()> {
        if params.items.is_empty() {
            return Ok(());
        }
        let mut state = self.state.lock().await;
        let history_mode = history_mode_from_state(&state, params.thread_id);
        let mut persisted_items = into_persisted_rollout_items(params.items, history_mode);
        if persisted_items.is_empty() {
            return Ok(());
        }
        state.calls.append_items += 1;
        let appends_compacted_media_repair = persisted_items.iter().any(|item| {
            matches!(
                item,
                RolloutItem::Compacted(compacted)
                    if compacted.replacement_history_media_repair
            )
        });
        let appends_thread_rollback = persisted_items
            .iter()
            .any(|item| matches!(item.event_msg(), Some(EventMsg::ThreadRolledBack(_))));
        let fail_after_commit = match state.fail_next_operation {
            Some(InMemoryThreadStoreFailure::HistoryAppend) => {
                state.fail_next_operation = None;
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "injected in-memory thread-store {} failure",
                        InMemoryThreadStoreFailure::HistoryAppend.operation()
                    ),
                });
            }
            Some(InMemoryThreadStoreFailure::HistoryFlush)
                if matches!(durability, InMemoryAppendDurability::Flushed) =>
            {
                state.fail_next_operation = None;
                Some(InMemoryThreadStoreFailure::HistoryFlush)
            }
            Some(InMemoryThreadStoreFailure::CompactedMediaRepairAppend)
                if appends_compacted_media_repair =>
            {
                state.fail_next_operation = None;
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "injected in-memory thread-store {} failure",
                        InMemoryThreadStoreFailure::CompactedMediaRepairAppend.operation()
                    ),
                });
            }
            Some(InMemoryThreadStoreFailure::CompactedMediaRepairFlush)
                if appends_compacted_media_repair =>
            {
                match durability {
                    InMemoryAppendDurability::Queued => {
                        let history_len =
                            state.histories.get(&params.thread_id).map_or(0, Vec::len);
                        state.compacted_media_repair_flush_rollback =
                            Some((params.thread_id, history_len));
                    }
                    InMemoryAppendDurability::Flushed => {
                        state.calls.flush_thread += 1;
                        state.fail_next_operation = None;
                        return Err(ThreadStoreError::Internal {
                            message: format!(
                                "injected in-memory thread-store {} failure",
                                InMemoryThreadStoreFailure::CompactedMediaRepairFlush.operation()
                            ),
                        });
                    }
                }
                None
            }
            Some(InMemoryThreadStoreFailure::ThreadRollbackAppend) if appends_thread_rollback => {
                state.fail_next_operation = None;
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "injected in-memory thread-store {} failure",
                        InMemoryThreadStoreFailure::ThreadRollbackAppend.operation()
                    ),
                });
            }
            Some(InMemoryThreadStoreFailure::ThreadRollbackFlush)
                if appends_thread_rollback
                    && matches!(durability, InMemoryAppendDurability::Flushed) =>
            {
                state.fail_next_operation = None;
                Some(InMemoryThreadStoreFailure::ThreadRollbackFlush)
            }
            Some(InMemoryThreadStoreFailure::ThreadRollbackVerificationRead)
                if appends_thread_rollback
                    && matches!(durability, InMemoryAppendDurability::Flushed) =>
            {
                state.fail_next_operation = None;
                state.fail_next_rollback_verification_read = true;
                Some(InMemoryThreadStoreFailure::ThreadRollbackVerificationRead)
            }
            Some(InMemoryThreadStoreFailure::ThreadRollbackResponseRead)
                if appends_thread_rollback
                    && matches!(durability, InMemoryAppendDurability::Flushed) =>
            {
                state.fail_next_operation = None;
                state.fail_next_rollback_response_read = true;
                None
            }
            Some(
                InMemoryThreadStoreFailure::HistoryFlush
                | InMemoryThreadStoreFailure::SubAgentCompletionAppend
                | InMemoryThreadStoreFailure::SubAgentCompletionPrefix
                | InMemoryThreadStoreFailure::SubAgentCompletionPresentationFlush
                | InMemoryThreadStoreFailure::ThreadMetadataUpdate
                | InMemoryThreadStoreFailure::CompactedMediaRepairAppend
                | InMemoryThreadStoreFailure::CompactedMediaRepairFlush
                | InMemoryThreadStoreFailure::ThreadRollbackAppend
                | InMemoryThreadStoreFailure::ThreadRollbackFlush
                | InMemoryThreadStoreFailure::ThreadRollbackVerificationRead
                | InMemoryThreadStoreFailure::ThreadRollbackResponseRead
                | InMemoryThreadStoreFailure::ThreadShutdown
                | InMemoryThreadStoreFailure::ThreadDiscard,
            )
            | None => None,
        };
        if matches!(durability, InMemoryAppendDurability::Flushed) {
            state.calls.flush_thread += 1;
        }
        let history = state.histories.entry(params.thread_id).or_default();
        if persisted_items
            .iter()
            .any(|item| matches!(item, RolloutItem::Compacted(_)))
        {
            codex_rollout::stamp_item_ordinals(
                codex_rollout::next_model_id_ordinals(history).0,
                &mut persisted_items,
            );
        }
        history.extend(persisted_items);
        if let Some(failure) = fail_after_commit {
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "injected in-memory thread-store {} failure",
                    failure.operation()
                ),
            });
        }
        Ok(())
    }

    async fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        let mut state = self.state.lock().await;
        state.calls.load_history += 1;
        if state.fail_next_rollback_verification_read {
            state.fail_next_rollback_verification_read = false;
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "injected in-memory thread-store {} failure",
                    InMemoryThreadStoreFailure::ThreadRollbackVerificationRead.operation()
                ),
            });
        }
        let items =
            state
                .histories
                .get(&params.thread_id)
                .ok_or(ThreadStoreError::ThreadNotFound {
                    thread_id: params.thread_id,
                })?;
        let history_mode = history_mode_from_state(&state, params.thread_id);
        reject_paginated_history_mode(history_mode)?;
        Ok(StoredThreadHistory {
            revision: None,
            thread_id: params.thread_id,
            items: items.clone(),
        })
    }

    async fn load_latest_model_context(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreResult<StoredModelContext> {
        let mut state = self.state.lock().await;
        state.calls.load_latest_model_context += 1;
        let items =
            state
                .histories
                .get(&params.thread_id)
                .ok_or(ThreadStoreError::ThreadNotFound {
                    thread_id: params.thread_id,
                })?;
        Ok(StoredModelContext {
            revision: None,
            thread_id: params.thread_id,
            items: items.clone(),
        })
    }

    async fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreResult<StoredThread> {
        let mut state = self.state.lock().await;
        state.calls.read_thread += 1;
        if state.fail_next_rollback_response_read {
            state.fail_next_rollback_response_read = false;
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "injected in-memory thread-store {} failure",
                    InMemoryThreadStoreFailure::ThreadRollbackResponseRead.operation()
                ),
            });
        }
        if params.include_history {
            state.calls.read_thread_with_history += 1;
            reject_paginated_history_mode(history_mode_from_state(&state, params.thread_id))?;
        }
        let thread = stored_thread_from_state(&state, params.thread_id, params.include_history)?;
        Ok(thread)
    }

    async fn read_thread_by_rollout_path(
        &self,
        params: ReadThreadByRolloutPathParams,
    ) -> ThreadStoreResult<StoredThread> {
        let mut state = self.state.lock().await;
        state.calls.read_thread_by_rollout_path += 1;
        let Some(thread_id) = state.rollout_paths.get(&params.rollout_path).copied() else {
            return Err(ThreadStoreError::InvalidRequest {
                message: format!(
                    "in-memory thread store does not know rollout path {}",
                    params.rollout_path.display()
                ),
            });
        };
        if params.include_history {
            reject_paginated_history_mode(history_mode_from_state(&state, thread_id))?;
        }
        let thread = stored_thread_from_state(&state, thread_id, params.include_history)?;
        Ok(thread)
    }

    async fn list_threads(&self) -> ThreadStoreResult<ThreadPage> {
        let mut state = self.state.lock().await;
        state.calls.list_threads += 1;
        let mut items = state
            .created_threads
            .keys()
            .map(|thread_id| {
                stored_thread_from_state(&state, *thread_id, /*include_history*/ false)
            })
            .collect::<ThreadStoreResult<Vec<_>>>()?;
        items.sort_by_key(|item| item.thread_id.to_string());
        Ok(ThreadPage {
            items,
            next_cursor: state.repeated_list_threads_cursor.clone(),
        })
    }

    async fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreResult<StoredThread> {
        if params.patch.project_id.is_some() {
            return Err(ThreadStoreError::Unsupported {
                operation: "projects",
            });
        }
        let mut state = self.state.lock().await;
        state.calls.update_thread_metadata += 1;
        if state.fail_next_operation == Some(InMemoryThreadStoreFailure::ThreadMetadataUpdate) {
            state.fail_next_operation = None;
            return Err(ThreadStoreError::Internal {
                message: "injected in-memory thread-store thread metadata update failure"
                    .to_string(),
            });
        }
        if !state.created_threads.contains_key(&params.thread_id) {
            return Err(ThreadStoreError::ThreadNotFound {
                thread_id: params.thread_id,
            });
        }
        if let Some(name) = params.patch.name.clone() {
            state.names.insert(params.thread_id, name);
        }
        state
            .metadata_updates
            .entry(params.thread_id)
            .or_default()
            .merge(params.patch);
        stored_thread_from_state(&state, params.thread_id, /*include_history*/ false)
    }

    async fn move_thread_to_section(
        &self,
        params: MoveThreadToSectionParams,
    ) -> ThreadStoreResult<()> {
        if params
            .section
            .as_deref()
            .is_some_and(|section| section.trim().is_empty())
        {
            return Err(ThreadStoreError::InvalidRequest {
                message: "section must not be empty".to_owned(),
            });
        }
        if params.section.is_none() && params.before_thread_id.is_some() {
            return Err(ThreadStoreError::InvalidRequest {
                message: "before thread cannot be specified without a section".to_owned(),
            });
        }

        let mut state = self.state.lock().await;
        if !state.created_threads.contains_key(&params.thread_id) {
            return Err(ThreadStoreError::ThreadNotFound {
                thread_id: params.thread_id,
            });
        }
        let previous_section = state.sections.get(&params.thread_id).cloned();
        let Some(section) = params.section.as_deref() else {
            state.sections.remove(&params.thread_id);
            state.section_positions.remove(&params.thread_id);
            state.section_entered_at.remove(&params.thread_id);
            return Ok(());
        };
        if let Some(before_thread_id) = params.before_thread_id {
            if before_thread_id == params.thread_id {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!("thread {} cannot be moved before itself", params.thread_id),
                });
            }
            let before_section = state.sections.get(&before_thread_id).map(String::as_str);
            if before_section != Some(section) {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!(
                        "before thread {before_thread_id} is not in section {section}"
                    ),
                });
            }
        }

        let mut ordered_thread_ids = state
            .sections
            .iter()
            .filter(|(thread_id, current_section)| {
                **thread_id != params.thread_id && current_section.as_str() == section
            })
            .map(|(thread_id, _)| *thread_id)
            .collect::<Vec<_>>();
        ordered_thread_ids.sort_by_key(|thread_id| {
            (
                state
                    .section_positions
                    .get(thread_id)
                    .copied()
                    .unwrap_or(i64::MAX),
                thread_id.to_string(),
            )
        });
        let insert_at = params
            .before_thread_id
            .and_then(|before_thread_id| {
                ordered_thread_ids
                    .iter()
                    .position(|thread_id| *thread_id == before_thread_id)
            })
            .unwrap_or(ordered_thread_ids.len());
        ordered_thread_ids.insert(insert_at, params.thread_id);
        for (index, thread_id) in ordered_thread_ids.into_iter().enumerate() {
            let position = i64::try_from(index)
                .unwrap_or(i64::MAX)
                .saturating_add(1)
                .saturating_mul(1_000_000);
            state.section_positions.insert(thread_id, position);
        }
        if previous_section.as_deref() != Some(section) {
            state
                .section_entered_at
                .insert(params.thread_id, Utc::now());
            state.sections.insert(params.thread_id, section.to_owned());
        }
        Ok(())
    }
}

impl ThreadStore for InMemoryThreadStore {
    fn load_canonical_artifact_segments(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, crate::StoredCanonicalArtifactSegments> {
        Box::pin(async move {
            let state = self.state.lock().await;
            let items =
                state
                    .histories
                    .get(&params.thread_id)
                    .ok_or(ThreadStoreError::ThreadNotFound {
                        thread_id: params.thread_id,
                    })?;
            Ok(crate::StoredCanonicalArtifactSegments {
                segments: vec![items.clone()],
            })
        })
    }

    fn append_completion_items_and_flush(
        &self,
        params: AppendThreadItemsParams,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(completion::append(self, params))
    }

    fn load_sub_agent_completion_context_item(
        &self,
        params: crate::LoadSubAgentCompletionContextItemParams,
    ) -> ThreadStoreFuture<'_, Option<codex_protocol::models::ResponseItem>> {
        Box::pin(completion::context_item(self, params))
    }

    fn load_sub_agent_completion_presentation(
        &self,
        params: crate::LoadSubAgentCompletionPresentationParams,
    ) -> ThreadStoreFuture<'_, crate::StoredSubAgentCompletionPresentation> {
        Box::pin(completion::presentation(self, params))
    }

    fn model_ids(&self) -> ThreadStoreResult<Arc<dyn codex_state::SessionModelIdStore>> {
        Ok(self.model_ids.clone())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn accept_mailbox_input(
        &self,
        params: crate::AcceptMailboxInputParams,
    ) -> ThreadStoreFuture<'_, crate::StoredMailboxInput> {
        Box::pin(async move { self.mailbox.lock().await.accept(params) })
    }

    fn accept_mailbox_input_with_authority(
        &self,
        params: crate::AcceptMailboxInputParams,
        authority: crate::MailboxFinalSubscriptionAuthority,
    ) -> ThreadStoreFuture<'_, crate::StoredMailboxInput> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .accept_with_authority(params, Some(authority))
        })
    }

    fn lookup_active_mailbox_final_subscription(
        &self,
        receiver: codex_protocol::ThreadId,
        sender: codex_protocol::ThreadId,
    ) -> ThreadStoreFuture<'_, Option<crate::MailboxFinalSubscription>> {
        Box::pin(async move {
            Ok(self
                .mailbox
                .lock()
                .await
                .lookup_active_final_subscription(receiver, sender))
        })
    }

    fn lookup_mailbox_final_subscription(
        &self,
        receiver: codex_protocol::ThreadId,
        message_id: String,
    ) -> ThreadStoreFuture<'_, Option<crate::MailboxFinalSubscription>> {
        Box::pin(async move {
            Ok(self
                .mailbox
                .lock()
                .await
                .lookup_final_subscription(receiver, &message_id))
        })
    }

    fn read_active_mailbox_final_subscriptions_for_thread(
        &self,
        thread_id: codex_protocol::ThreadId,
    ) -> ThreadStoreFuture<'_, Vec<crate::MailboxFinalSubscription>> {
        Box::pin(async move {
            Ok(self
                .mailbox
                .lock()
                .await
                .active_final_subscriptions_for_thread(thread_id))
        })
    }

    fn supersede_mailbox_final_subscription(
        &self,
        receiver: codex_protocol::ThreadId,
        sender: codex_protocol::ThreadId,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .supersede_final_subscription(receiver, sender);
            Ok(())
        })
    }

    fn supersede_mailbox_final_subscription_message(
        &self,
        receiver: codex_protocol::ThreadId,
        message_id: String,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .supersede_final_subscription_message(receiver, &message_id);
            Ok(())
        })
    }

    fn supersede_mailbox_final_subscriptions_for_threads(
        &self,
        thread_ids: Vec<codex_protocol::ThreadId>,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .supersede_final_subscriptions_for_threads(&thread_ids);
            Ok(())
        })
    }

    fn acknowledge_mailbox_final_subscription_delivery(
        &self,
        receiver: codex_protocol::ThreadId,
        message_id: String,
        turn_id: String,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .acknowledge_final_subscription_delivery(receiver, &message_id, &turn_id)
        })
    }

    fn lookup_mailbox_input<'a>(
        &'a self,
        receiver_thread_id: codex_protocol::ThreadId,
        submission_key: &'a str,
    ) -> ThreadStoreFuture<'a, Option<crate::StoredMailboxInput>> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .lookup(receiver_thread_id, submission_key)
        })
    }

    fn lookup_mailbox_claim(
        &self,
        invocation: crate::MailboxInvocation,
    ) -> ThreadStoreFuture<'_, Option<crate::MailboxClaim>> {
        Box::pin(async move { self.mailbox.lock().await.lookup_claim(&invocation) })
    }

    fn claim_mailbox_input(
        &self,
        params: crate::ClaimMailboxInputParams,
    ) -> ThreadStoreFuture<'_, crate::MailboxClaim> {
        Box::pin(async move { self.mailbox.lock().await.claim(params) })
    }

    fn recover_mailbox_delivery(
        &self,
        params: crate::ClaimMailboxInputParams,
    ) -> ThreadStoreFuture<'_, crate::RecoveredMailboxClaim> {
        Box::pin(async move {
            let history = self
                .state
                .lock()
                .await
                .histories
                .get(&params.invocation.receiver_thread_id)
                .cloned();
            self.mailbox
                .lock()
                .await
                .recover(params, history.as_deref())
        })
    }

    fn load_mailbox_canonical_history(
        &self,
        receiver_thread_id: codex_protocol::ThreadId,
    ) -> ThreadStoreFuture<'_, Vec<codex_rollout::RolloutItem>> {
        Box::pin(async move {
            self.state
                .lock()
                .await
                .histories
                .get(&receiver_thread_id)
                .cloned()
                .ok_or_else(|| ThreadStoreError::Conflict {
                    message: "mailbox receiver history is not materialized".to_string(),
                })
        })
    }

    fn reject_mailbox_input(
        &self,
        params: crate::RejectMailboxInputParams,
    ) -> ThreadStoreFuture<'_, crate::StoredMailboxInput> {
        Box::pin(async move { self.mailbox.lock().await.reject(params) })
    }

    fn reconcile_mailbox_delivery(
        &self,
        params: crate::ReconcileMailboxDeliveryParams,
    ) -> ThreadStoreFuture<'_, crate::MailboxClaim> {
        Box::pin(async move {
            let history = self
                .state
                .lock()
                .await
                .histories
                .get(&params.claim.invocation.receiver_thread_id)
                .cloned();
            self.mailbox
                .lock()
                .await
                .reconcile(params, history.as_deref())
        })
    }

    fn read_mailbox_inventory(
        &self,
        receiver: codex_protocol::ThreadId,
    ) -> ThreadStoreFuture<'_, crate::MailboxInventory> {
        Box::pin(async move { self.mailbox.lock().await.read_inventory(receiver) })
    }

    fn has_pending_mailbox_inventory(
        &self,
        notification: crate::MailboxInventoryNotification,
    ) -> ThreadStoreFuture<'_, bool> {
        Box::pin(async move {
            self.mailbox
                .lock()
                .await
                .has_pending_inventory(&notification)
        })
    }

    fn prepare_mailbox_inventory(
        &self,
        receiver: codex_protocol::ThreadId,
    ) -> ThreadStoreFuture<'_, Option<crate::MailboxInventoryNotification>> {
        Box::pin(async move { self.mailbox.lock().await.prepare_inventory(receiver) })
    }

    fn recover_mailbox_inventory(
        &self,
        notification: crate::MailboxInventoryNotification,
    ) -> ThreadStoreFuture<'_, crate::MailboxInventoryRecovery> {
        Box::pin(async move {
            let history = self
                .state
                .lock()
                .await
                .histories
                .get(&notification.receiver_thread_id)
                .cloned();
            self.mailbox
                .lock()
                .await
                .recover_inventory(&notification, history.as_deref())
        })
    }

    fn reconcile_mailbox_inventory(
        &self,
        notification: crate::MailboxInventoryNotification,
    ) -> ThreadStoreFuture<'_, crate::MailboxInventoryAcknowledgement> {
        Box::pin(async move {
            let history = self
                .state
                .lock()
                .await
                .histories
                .get(&notification.receiver_thread_id)
                .cloned();
            self.mailbox
                .lock()
                .await
                .reconcile_inventory(notification, history.as_deref())
        })
    }

    fn cancel_mailbox_inventory(
        &self,
        notification: crate::MailboxInventoryNotification,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let history = self
                .state
                .lock()
                .await
                .histories
                .get(&notification.receiver_thread_id)
                .cloned();
            self.mailbox
                .lock()
                .await
                .cancel_inventory(notification, history.as_deref())
        })
    }

    fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::create_thread(self, params))
    }

    fn resume_thread(
        &self,
        params: ResumeThreadParams,
    ) -> ThreadStoreFuture<'_, Arc<Vec<RolloutItem>>> {
        Box::pin(InMemoryThreadStore::resume_thread(self, params))
    }

    fn append_items(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(self.append_items_with_durability(params, InMemoryAppendDurability::Queued))
    }

    fn append_items_and_flush(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(self.append_items_with_durability(params, InMemoryAppendDurability::Flushed))
    }

    fn persist_thread(
        &self,
        _thread_id: ThreadId,
        _context: PersistContext,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.state.lock().await.calls.persist_thread += 1;
            Ok(())
        })
    }

    fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.flush_thread += 1;
            if let Some((repair_thread_id, history_len)) =
                state.compacted_media_repair_flush_rollback.take()
                && repair_thread_id == thread_id
            {
                if let Some(history) = state.histories.get_mut(&thread_id) {
                    history.truncate(history_len);
                }
                state.fail_next_operation = None;
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "injected in-memory thread-store {} failure",
                        InMemoryThreadStoreFailure::CompactedMediaRepairFlush.operation()
                    ),
                });
            }
            Ok(())
        })
    }

    fn shutdown_thread(&self, _thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.shutdown_thread += 1;
            if matches!(
                state.fail_next_operation,
                Some(InMemoryThreadStoreFailure::ThreadShutdown)
            ) {
                state.fail_next_operation = None;
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "injected in-memory thread-store {} failure",
                        InMemoryThreadStoreFailure::ThreadShutdown.operation()
                    ),
                });
            }
            Ok(())
        })
    }

    fn discard_thread(&self, _thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.discard_thread += 1;
            if matches!(
                state.fail_next_operation,
                Some(InMemoryThreadStoreFailure::ThreadDiscard)
            ) {
                state.fail_next_operation = None;
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "injected in-memory thread-store {} failure",
                        InMemoryThreadStoreFailure::ThreadDiscard.operation()
                    ),
                });
            }
            Ok(())
        })
    }

    fn load_history(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredThreadHistory> {
        Box::pin(InMemoryThreadStore::load_history(self, params))
    }

    fn load_latest_model_context(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredModelContext> {
        Box::pin(InMemoryThreadStore::load_latest_model_context(self, params))
    }

    fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(InMemoryThreadStore::read_thread(self, params))
    }

    fn read_thread_by_rollout_path(
        &self,
        params: ReadThreadByRolloutPathParams,
    ) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(InMemoryThreadStore::read_thread_by_rollout_path(
            self, params,
        ))
    }

    fn list_threads(&self, params: ListThreadsParams) -> ThreadStoreFuture<'_, ThreadPage> {
        Box::pin(async move {
            let mut page = InMemoryThreadStore::list_threads(self).await?;
            match params.relation_filter {
                Some(ThreadRelationFilter::DirectChildrenOf(parent_thread_id)) => {
                    page.items
                        .retain(|thread| thread.parent_thread_id == Some(parent_thread_id));
                }
                Some(ThreadRelationFilter::AttachedThreadsOf(parent)) => {
                    page.items
                        .retain(|thread| thread.attached_to_thread_id == Some(parent));
                }
                Some(ThreadRelationFilter::DescendantsOf(ancestor_thread_id)) => {
                    let mut subtree = HashSet::from([ancestor_thread_id]);
                    loop {
                        let mut discovered = false;
                        for thread in &page.items {
                            if thread
                                .parent_thread_id
                                .is_some_and(|parent_thread_id| subtree.contains(&parent_thread_id))
                            {
                                discovered |= subtree.insert(thread.thread_id);
                            }
                        }
                        if !discovered {
                            break;
                        }
                    }
                    page.items.retain(|thread| {
                        thread.thread_id != ancestor_thread_id
                            && subtree.contains(&thread.thread_id)
                    });
                }
                Some(ThreadRelationFilter::IncludeAttached) => {}
                None => page
                    .items
                    .retain(|thread| thread.attached_to_thread_id.is_none()),
            }
            if let Some(section) = params.section.as_ref() {
                page.items.retain(|thread| {
                    thread.section.as_ref().map(|section| section.id.as_str()) == section.as_deref()
                });
            }
            if let Some(ids) = &params.included_thread_ids {
                page.items.retain(|thread| ids.contains(&thread.thread_id));
            }
            if params.sort_key == ThreadSortKey::SectionPosition {
                page.items.sort_by_key(|thread| {
                    (
                        thread.section_position.unwrap_or(i64::MAX),
                        thread.thread_id.to_string(),
                    )
                });
                if params.sort_direction == crate::SortDirection::Desc {
                    page.items.reverse();
                }
            }
            Ok(page)
        })
    }

    fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, Option<StoredThread>> {
        Box::pin(async move {
            let updated = InMemoryThreadStore::update_thread_metadata(self, params).await?;
            Ok((!self.omit_metadata_update_result.load(Ordering::Relaxed)).then_some(updated))
        })
    }

    fn move_thread_to_section(
        &self,
        params: MoveThreadToSectionParams,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::move_thread_to_section(self, params))
    }

    fn archive_thread(&self, _params: ArchiveThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.state.lock().await.calls.archive_thread += 1;
            Ok(())
        })
    }

    fn unarchive_thread(&self, params: ArchiveThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            state.calls.unarchive_thread += 1;
            stored_thread_from_state(&state, params.thread_id, /*include_history*/ false)
        })
    }

    fn delete_thread(&self, params: DeleteThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::delete_thread(self, params))
    }

    fn delete_threads(&self, params: crate::DeleteThreadsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(InMemoryThreadStore::delete_threads(self, params))
    }
}

fn stored_thread_from_state(
    state: &InMemoryThreadStoreState,
    thread_id: ThreadId,
    include_history: bool,
) -> ThreadStoreResult<StoredThread> {
    let created = state
        .created_threads
        .get(&thread_id)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    let history_items = state.histories.get(&thread_id).cloned().unwrap_or_default();
    let history = include_history.then(|| StoredThreadHistory {
        revision: None,
        thread_id,
        items: history_items.clone(),
    });
    let name = state.names.get(&thread_id).cloned().flatten();
    let metadata = state.metadata_updates.get(&thread_id);
    let rollout_path = state
        .rollout_paths
        .iter()
        .find_map(|(path, mapped_thread_id)| {
            (*mapped_thread_id == thread_id).then(|| path.clone())
        });

    Ok(StoredThread {
        creator_user_id: created
            .creator_user_id
            .clone()
            .or_else(|| metadata.and_then(|metadata| metadata.creator_user_id.clone())),
        creator_account_id: created
            .creator_account_id
            .clone()
            .or_else(|| metadata.and_then(|metadata| metadata.creator_account_id.clone())),
        originator: (!created.originator.is_empty()).then(|| created.originator.clone()),
        thread_id,
        extra_config: created.extra_config.clone(),
        rollout_path: metadata
            .and_then(|metadata| metadata.rollout_path.clone())
            .or(rollout_path),
        forked_from_id: created.forked_from_id,
        attached_to_thread_id: created.forked_from_id.filter(|_| created.attached_thread),
        parent_thread_id: created.parent_thread_id,
        preview: metadata
            .and_then(|metadata| metadata.preview.clone())
            .unwrap_or_default(),
        name,
        model_provider: metadata
            .and_then(|metadata| metadata.model_provider.clone())
            .unwrap_or_else(|| "test".to_string()),
        model: metadata.and_then(|metadata| metadata.model.clone()),
        service_tier: metadata
            .and_then(|metadata| metadata.service_tier.clone())
            .flatten(),
        reasoning_effort: metadata
            .and_then(|metadata| metadata.reasoning_effort.clone())
            .flatten(),
        created_at: metadata
            .and_then(|metadata| metadata.created_at)
            .unwrap_or_else(Utc::now),
        updated_at: metadata
            .and_then(|metadata| metadata.updated_at)
            .unwrap_or_else(Utc::now),
        recency_at: metadata
            .and_then(|metadata| metadata.advance_recency_at.or(metadata.updated_at))
            .unwrap_or_else(Utc::now),
        archived_at: None,
        section: state
            .sections
            .get(&thread_id)
            .cloned()
            .map(|id| codex_state::ThreadSection {
                name: if id == codex_state::PINNED_THREAD_SECTION_ID {
                    codex_state::PINNED_THREAD_SECTION_NAME.to_string()
                } else {
                    id.clone()
                },
                id,
                appearance: None,
            }),
        section_position: state.section_positions.get(&thread_id).copied(),
        section_entered_at: state.section_entered_at.get(&thread_id).copied(),
        project_id: None,
        daybreak_enabled: metadata.and_then(|metadata| metadata.daybreak_enabled),
        cwd: metadata
            .and_then(|metadata| metadata.cwd.clone())
            .unwrap_or_default(),
        cli_version: metadata
            .and_then(|metadata| metadata.cli_version.clone())
            .unwrap_or_else(|| "test".to_string()),
        source: metadata
            .and_then(|metadata| metadata.source.clone())
            .unwrap_or_else(|| created.source.clone()),
        history_mode: created.history_mode,
        thread_source: metadata
            .and_then(|metadata| metadata.thread_source.clone())
            .unwrap_or_else(|| created.thread_source.clone()),
        agent_nickname: metadata.and_then(|metadata| metadata.agent_nickname.clone().flatten()),
        agent_role: metadata.and_then(|metadata| metadata.agent_role.clone().flatten()),
        agent_path: metadata.and_then(|metadata| metadata.agent_path.clone().flatten()),
        git_info: metadata.and_then(git_info_from_patch),
        approval_mode: metadata
            .and_then(|metadata| metadata.approval_mode)
            .unwrap_or(AskForApproval::Never),
        permission_profile: metadata
            .and_then(|metadata| metadata.permission_profile.clone())
            .unwrap_or_else(PermissionProfile::read_only),
        token_usage: metadata.and_then(|metadata| metadata.token_usage.clone()),
        first_user_message: metadata.and_then(|metadata| metadata.first_user_message.clone()),
        history,
    })
}

fn history_mode_from_state(
    state: &InMemoryThreadStoreState,
    thread_id: ThreadId,
) -> ThreadHistoryMode {
    state
        .created_threads
        .get(&thread_id)
        .map(|thread| thread.history_mode)
        .unwrap_or_default()
}

fn git_info_from_patch(patch: &ThreadMetadataPatch) -> Option<codex_protocol::protocol::GitInfo> {
    let git_info = patch.git_info.as_ref()?;
    let sha = git_info.sha.clone().flatten();
    let branch = git_info.branch.clone().flatten();
    let origin_url = git_info.origin_url.clone().flatten();
    if sha.is_none() && branch.is_none() && origin_url.is_none() {
        return None;
    }
    Some(codex_protocol::protocol::GitInfo {
        commit_hash: sha.as_deref().map(codex_git_utils::GitSha::new),
        branch,
        repository_url: origin_url,
    })
}

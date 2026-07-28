//! Ambiguous canonical commit must stop retries and later manual compaction.

use std::any::Any;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use codex_thread_store::AppendThreadItemsParams;
use codex_thread_store::ArchiveThreadParams;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::DeleteThreadParams;
use codex_thread_store::ListThreadsParams;
use codex_thread_store::LoadSubAgentCompletionContextItemParams;
use codex_thread_store::LoadSubAgentCompletionPresentationParams;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::PersistContext;
use codex_thread_store::ReadThreadByRolloutPathParams;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::StoredModelContext;
use codex_thread_store::StoredSubAgentCompletionPresentation;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadPage;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreFuture;
use codex_thread_store::UpdateThreadMetadataParams;
use codex_utils_absolute_path::test_support::PathExt;
use core_test_support::responses;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use test_case::test_case;

struct AmbiguousAssistantStore {
    inner: LocalThreadStore,
    failed_appends: AtomicUsize,
    settings_failure: bool,
}

impl AmbiguousAssistantStore {
    async fn new(home: &Path) -> anyhow::Result<Self> {
        let config = LocalThreadStoreConfig {
            codex_home: home.to_path_buf(),
            sqlite: codex_state::SqliteConfig::new_for_testing(home.abs()),
            default_model_provider_id: "openai".to_string(),
        };
        let state = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await?;
        Ok(Self {
            inner: LocalThreadStore::new(config, Some(state)),
            failed_appends: AtomicUsize::new(0),
            settings_failure: false,
        })
    }
}

macro_rules! delegate_store_methods {
    ($(fn $name:ident($param:ident: $params:ty) -> $result:ty;)*) => {
        $(fn $name(&self, $param: $params) -> ThreadStoreFuture<'_, $result> {
            ThreadStore::$name(&self.inner, $param)
        })*
    };
}

impl ThreadStore for AmbiguousAssistantStore {
    fn model_ids(
        &self,
    ) -> codex_thread_store::ThreadStoreResult<Arc<dyn codex_state::SessionModelIdStore>> {
        self.inner.model_ids()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn supports_paginated_history_lists(&self) -> bool {
        self.inner.supports_paginated_history_lists()
    }

    delegate_store_methods! {
        fn create_thread(params: CreateThreadParams) -> ();
        fn resume_thread(params: ResumeThreadParams) -> Arc<Vec<RolloutItem>>;
        fn discard_thread(thread_id: ThreadId) -> ();
        fn load_history(params: LoadThreadHistoryParams) -> StoredThreadHistory;
        fn load_latest_model_context(params: LoadThreadHistoryParams) -> StoredModelContext;
        fn load_sub_agent_completion_context_item(
            params: LoadSubAgentCompletionContextItemParams
        ) -> Option<codex_protocol::models::ResponseItem>;
        fn load_sub_agent_completion_presentation(
            params: LoadSubAgentCompletionPresentationParams
        ) -> StoredSubAgentCompletionPresentation;
        fn read_thread(params: ReadThreadParams) -> StoredThread;
        fn read_thread_by_rollout_path(params: ReadThreadByRolloutPathParams) -> StoredThread;
        fn list_threads(params: ListThreadsParams) -> ThreadPage;
        fn update_thread_metadata(params: UpdateThreadMetadataParams) -> Option<StoredThread>;
        fn archive_thread(params: ArchiveThreadParams) -> ();
        fn unarchive_thread(params: ArchiveThreadParams) -> StoredThread;
        fn delete_thread(params: DeleteThreadParams) -> ();
        fn flush_thread(thread_id: ThreadId) -> ();
        fn shutdown_thread(thread_id: ThreadId) -> ();
    }

    fn append_completion_items_and_flush(
        &self,
        params: AppendThreadItemsParams,
    ) -> ThreadStoreFuture<'_, ()> {
        self.inner.append_completion_items_and_flush(params)
    }

    fn persist_thread(
        &self,
        thread_id: ThreadId,
        context: PersistContext,
    ) -> ThreadStoreFuture<'_, ()> {
        self.inner.persist_thread(thread_id, context)
    }

    fn append_items(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let fails = params.items.iter().any(|item| {
                if self.settings_failure {
                    matches!(item, RolloutItem::EventMsg { event: EventMsg::ThreadSettingsApplied(_), .. })
                } else {
                    matches!(item, RolloutItem::ResponseItem(envelope)
                        if matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "assistant"))
                }
            });
            if fails {
                self.inner.append_items_and_flush(params).await?;
                self.failed_appends.fetch_add(1, Ordering::SeqCst);
                return Err(ThreadStoreError::Internal {
                    message: "metadata projection failed after canonical commit".to_string(),
                });
            }
            self.inner.append_items(params).await
        })
    }
}

#[test_case(ThreadHistoryMode::Legacy, false, false; "legacy_local_retry")]
#[test_case(ThreadHistoryMode::Legacy, true, false; "legacy_remote_retry")]
#[test_case(ThreadHistoryMode::Paginated, false, false; "paginated_local_retry")]
#[test_case(ThreadHistoryMode::Paginated, true, false; "paginated_remote_retry")]
#[test_case(ThreadHistoryMode::Legacy, false, true; "legacy_completed_stream")]
#[test_case(ThreadHistoryMode::Paginated, true, true; "paginated_completed_stream")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_publication_prevents_stream_retry_and_manual_compaction(
    history_mode: ThreadHistoryMode,
    remote_compaction: bool,
    completed_stream: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mut events = vec![
        responses::ev_response_created("first"),
        responses::ev_assistant_message("canonical-before-failure", "accepted before disconnect"),
    ];
    if completed_stream {
        events.push(responses::ev_completed("first"));
    }
    // An incomplete stream ordinarily retries; a completed one must still report failure.
    let response = responses::mount_sse_once(&server, responses::sse(events)).await;
    let home = Arc::new(tempfile::tempdir()?);
    let store = Arc::new(AmbiguousAssistantStore::new(home.path()).await?);
    let test = test_codex()
        .with_home(home)
        .with_thread_store(store.clone())
        .with_history_mode(history_mode)
        .with_config(move |config| {
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(1);
            config
                .features
                .set_enabled(Feature::RemoteCompaction, remote_compaction)
                .expect("compaction mode");
            config
                .features
                .set_enabled(Feature::RemoteCompactionV2, remote_compaction)
                .expect("compaction v2");
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "answer once".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let error = wait_for_event(&test.codex, |event| matches!(event, EventMsg::Error(_))).await;
    assert!(
        matches!(error, EventMsg::Error(error) if error.message.contains("canonical reload required"))
    );
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(store.failed_appends.load(Ordering::SeqCst), 1);
    assert_eq!(response.requests().len(), 1);
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("captured requests")
            .iter()
            .filter(|request| request.url.path().ends_with("/responses"))
            .count(),
        1
    );

    // An accepted ambiguous write quarantines public admission itself. A rejected compaction
    // must not create another task merely to report the same publication failure later.
    let error = test
        .codex
        .submit(Op::Compact)
        .await
        .expect_err("quarantined history cannot admit manual compaction");
    assert_eq!(
        error.to_string(),
        "thread history must be reloaded before accepting more work"
    );
    while let Some(event) = test.codex.try_next_event()? {
        assert!(!matches!(
            event.msg,
            EventMsg::TurnStarted(_) | EventMsg::TurnComplete(_)
        ));
    }
    assert_eq!(response.requests().len(), 1);
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("captured requests")
            .iter()
            .filter(|request| request.url.path().ends_with("/responses"))
            .count(),
        1
    );
    assert_eq!(store.failed_appends.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn ambiguous_settings_append_rejects_admission_and_does_not_sample() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(&server, responses::sse_completed("unexpected")).await;
    let home = Arc::new(tempfile::tempdir()?);
    let mut store = AmbiguousAssistantStore::new(home.path()).await?;
    store.settings_failure = true;
    let store = Arc::new(store);
    let test = test_codex()
        .with_home(home)
        .with_thread_store(store.clone())
        .build_with_auto_env(&server)
        .await?;
    let result = test
        .codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "must not sample".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                service_tier: Some(Some("fast".to_string())),
                ..Default::default()
            }),
        )
        .await;
    assert!(
        matches!(result, Err(error) if error.to_string().contains("canonical reload required"))
    );
    assert_eq!(store.failed_appends.load(Ordering::SeqCst), 1);
    assert!(response.requests().is_empty());
    let retry = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "still must not sample".to_string(),
            text_elements: Vec::new(),
        }]))
        .await;
    assert!(retry.is_err());
    assert_eq!(store.failed_appends.load(Ordering::SeqCst), 1);
    assert!(response.requests().is_empty());
    Ok(())
}

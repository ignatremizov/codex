use super::ThreadEvictionOutcome;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::agent::LocalAgentControl;
use crate::codex_thread::CodexThread;
use crate::config::Config;
use crate::config::test_config;
use crate::session::SUBMISSION_CHANNEL_CAPACITY;
use crate::thread_manager::ThreadManagerState;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::sync::Arc;
use test_case::test_case;

#[derive(Clone, Copy)]
enum QueuePin {
    SourceAdmission,
    PendingSource,
    PendingTarget,
}

#[test_case(QueuePin::SourceAdmission; "source_admission")]
#[test_case(QueuePin::PendingSource; "pending_source")]
#[test_case(QueuePin::PendingTarget; "pending_target")]
#[tokio::test]
async fn exact_eviction_waits_for_queue_admission_and_pending_work(pin: QueuePin) {
    use super::ThreadEvictionOutcome;
    use crate::agent::control::AgentControlInput;
    use crate::agent::response_observation::ResponseObservationPolicy;
    use crate::agent::turn_queue::QueuedAgentTurn;

    let mut config = test_config().await;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("enable v2");
    let home = tempfile::tempdir().expect("temporary home");
    config.codex_home = home.path().to_path_buf().try_into().expect("absolute home");
    config.cwd = config.codex_home.clone();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root");
    let control = root
        .thread
        .session
        .services
        .local_agent_runtime
        .control(root.thread.session.session_id());
    let state = control.runtime.upgrade().expect("live manager");
    let membership = control.runtime.admit_start().expect("admit eviction");
    let child = spawn_v2_subagent(&control, &state, config, root.thread_id, "queue-pin").await;
    mark_thread_completed(&child.thread).await;
    let source_guard = match pin {
        QueuePin::SourceAdmission => Some(
            state
                .agent_turn_queue
                .acquire_source_admission(child.thread_id)
                .await,
        ),
        QueuePin::PendingSource | QueuePin::PendingTarget => {
            let (source, target_thread_id) = match pin {
                QueuePin::PendingSource => (child.thread.session.presentation_id(), root.thread_id),
                QueuePin::PendingTarget => (root.thread.session.presentation_id(), child.thread_id),
                QueuePin::SourceAdmission => unreachable!("handled above"),
            };
            state.agent_turn_queue.enqueue(QueuedAgentTurn {
                id: uuid::Uuid::now_v7(),
                control: control.clone(),
                source,
                target_thread_id,
                input: AgentControlInput::User(Vec::new()),
                start_options: Default::default(),
                response_observation: ResponseObservationPolicy::default(),
                task_preview: None,
                authored_selector: None,
            });
            None
        }
    };
    assert_eq!(
        state
            .try_evict_v2_thread(Arc::clone(&child.thread), &membership)
            .await
            .expect("try pinned eviction"),
        ThreadEvictionOutcome::Busy
    );
    assert!(manager.get_thread(child.thread_id).await.is_ok());
    drop(source_guard);
    state.agent_turn_queue.cancel_for_threads([child.thread_id]);
    assert_eq!(
        state
            .try_evict_v2_thread(child.thread, &membership)
            .await
            .expect("evict released runtime"),
        ThreadEvictionOutcome::Evicted
    );
    drop(membership);
    root.thread.shutdown_and_wait().await.expect("stop root");
}

#[tokio::test]
async fn residency_slot_reservation_unloads_oldest_idle_v2_agent() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = root
        .thread
        .session
        .services
        .local_agent_runtime
        .control(root.thread.session.session_id());
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &membership,
            /*protected_thread_id*/ None,
        )
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, "worker-1").await;
    first_slot.commit(first.thread_id);
    mark_thread_completed(first.thread.as_ref()).await;

    // Public message submission must honor the same eviction gate as MAv2 sends.
    let eviction_gate = Arc::clone(&first.thread.residency_gate).write_owned().await;
    let communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker_1").unwrap(),
        Vec::new(),
        "queued notice".into(),
        /*trigger_turn*/ false,
    );
    let delivery = first.thread.submit(Op::InterAgentCommunication {
        communication: communication.clone(),
        start_options: Default::default(),
    });
    let injected = (0..=SUBMISSION_CHANNEL_CAPACITY)
        .map(|index| {
            let mut message = communication.clone();
            message.id = Some(ResponseItemId::with_suffix("amsg", index));
            message.content = format!("injected notice {index}");
            message
        })
        .collect::<Vec<_>>();
    let injection = first.thread.inject_response_items(
        injected
            .iter()
            .map(InterAgentCommunication::to_model_input_item)
            .collect(),
    );
    tokio::pin!(delivery);
    tokio::pin!(injection);
    assert!(futures::poll!(delivery.as_mut()).is_pending());
    assert!(futures::poll!(injection.as_mut()).is_pending());
    drop(eviction_gate);
    delivery.await.expect("submit after eviction gate releases");
    // Drain each accepted prefix while the batch yields, then attempt capacity eviction.
    loop {
        tokio::task::yield_now().await;
        tokio::task::consume_budget().await;
        if let std::task::Poll::Ready(result) = futures::poll!(injection.as_mut()) {
            result.expect("inject after eviction gate releases");
            break;
        }
        first
            .thread
            .update_thread_settings(ThreadSettingsOverrides::default())
            .await
            .expect("dispatch the accepted prefix");
        assert_eq!(
            state
                .try_evict_v2_thread(Arc::clone(&first.thread), &membership)
                .await
                .unwrap(),
            ThreadEvictionOutcome::Busy,
        );
    }
    first
        .thread
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await
        .expect("dispatch queued notice before eviction");

    let second_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &membership,
            /*protected_thread_id*/ None,
        )
        .await
        .expect("second resident slot should evict the first idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    let retained = first
        .thread
        .session
        .services
        .local_agent_runtime
        .mailboxes
        .take(first.thread_id, |_| true);
    assert_eq!(retained.len(), 1 + injected.len());
    let mut canonical_ids = HashSet::new();
    let mut expected: Vec<crate::PendingAgentMessage> = vec![communication.into()];
    for (actual, mut message) in retained.iter().skip(1).zip(injected) {
        let canonical_id = actual.id.as_ref().expect("assigned canonical message ID");
        assert!(canonical_id.starts_with("amsg_"));
        assert_ne!(Some(canonical_id), message.id.as_ref());
        assert!(canonical_ids.insert(canonical_id));
        message.id = Some(canonical_id.clone());
        expected.push(message.into());
    }
    assert_eq!(retained, expected);
    let second = spawn_v2_subagent(&control, &state, config, root.thread_id, "worker-2").await;
    second_slot.commit(second.thread_id);

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
}

#[tokio::test]
async fn interrupted_v2_agent_reloads_after_residency_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = root
        .thread
        .session
        .services
        .local_agent_runtime
        .control(root.thread.session.session_id());
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &membership,
            /*protected_thread_id*/ None,
        )
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, "worker-1").await;
    first_slot.commit(first.thread_id);
    mark_thread_interrupted(first.thread.as_ref()).await;

    let second_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &membership,
            /*protected_thread_id*/ None,
        )
        .await
        .expect("second resident slot should evict the first interrupted idle agent");
    assert_eq!(
        control.get_status(first.thread_id).await,
        // This specialized source has no agent roster entry to retain its status.
        codex_protocol::protocol::AgentStatus::NotFound,
    );
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    let second =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, "worker-2").await;
    second_slot.commit(second.thread_id);
    mark_thread_completed(second.thread.as_ref()).await;

    control
        .ensure_v2_agent_loaded(config, first.thread_id, Some(Arc::clone(&root.thread)))
        .await
        .map(drop)
        .expect("evicted interrupted agent should reload from its persisted rollout");

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    let reloaded = manager
        .get_thread(first.thread_id)
        .await
        .expect("the specialized child is reloaded");
    assert!(!Arc::ptr_eq(&reloaded, &first.thread));
    assert_eq!(reloaded.session_source, first.thread.session_source);
    assert_eq!(
        control.completion_parent_for_child(reloaded.session.presentation_id(), root.thread_id),
        None,
        "restoring a specialized source must not install ordinary worker completion delivery",
    );
    match manager.get_thread(second.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => {
                assert_eq!(*thread_id, second.thread_id)
            }
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
}

#[tokio::test]
async fn interrupted_v2_residency_eviction_does_not_notify_parent() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = root
        .thread
        .session
        .services
        .local_agent_runtime
        .control(root.thread.session.session_id());
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let child_path = AgentPath::root().join("worker_1").expect("child path");
    let child_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path.clone()),
        agent_nickname: None,
        agent_role: None,
    });
    let membership = control.runtime.admit_start().expect("admit residency work");
    let first_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &membership,
            /*protected_thread_id*/ None,
        )
        .await
        .expect("first resident slot");
    let first = state
        .spawn_child_thread(
            crate::thread_manager::ThreadRegistrationMode::Immediate,
            crate::thread_manager::StartThreadOptions {
                session_source: Some(child_source.clone()),
                thread_source: Some(ThreadSource::Subagent),
                ..crate::thread_manager::StartThreadOptions::new(config.clone())
            },
            control.clone(),
            Some(root.thread_id),
            /*inherited_exec_policy*/ None,
            /*request_country*/ None,
        )
        .await
        .expect("spawn v2 child");
    first_slot.commit(first.thread_id);
    // This fixture isolates eviction, not the earlier legitimate interrupted-turn completion.
    mark_thread_interrupted(first.thread.as_ref()).await;
    control
        .maybe_start_completion_watcher(
            &first.thread,
            Some(child_source),
            child_path.to_string(),
            Some(child_path),
            MultiAgentVersion::V2,
        )
        .await;

    let _second_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &membership,
            /*protected_thread_id*/ None,
        )
        .await
        .expect("second resident slot should evict interrupted child");
    assert!(manager.get_thread(first.thread_id).await.is_err());
    assert!(
        root.thread
            .session
            .submission_admission
            .try_accept_completion_delivery()
            .is_some()
    );

    let unexpected_notification =
        tokio::time::timeout(std::time::Duration::from_millis(200), async {
            loop {
                let event = root.thread.next_event().await.expect("root event");
                if let EventMsg::ItemCompleted(event) = event.msg
                    && let codex_protocol::items::TurnItem::AgentMessage(item) = event.item
                    && item.has_sub_agent_completion_identity()
                {
                    break;
                }
            }
        })
        .await;
    assert!(unexpected_notification.is_err());
}

async fn spawn_v2_subagent(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    label: &str,
) -> crate::thread_manager::NewThread {
    state
        .spawn_child_thread(
            crate::thread_manager::ThreadRegistrationMode::Immediate,
            crate::thread_manager::StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Other(
                    label.to_string(),
                ))),
                thread_source: Some(ThreadSource::Subagent),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn v2 subagent")
}

async fn mark_thread_completed(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn.sub_id.clone(),
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn mark_thread_interrupted(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some(turn.sub_id.clone()),
                started_at: None,
                reason: TurnAbortReason::Interrupted,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn clear_active_turn(thread: &CodexThread) {
    // The fixture has no task runner to clear the turn after the terminal event.
    *thread.session.active_turn.lock().await = None;
}

//! Cancellation and goal-first contention against a real LiveThread publication boundary.
use super::*;
use codex_extension_api::PostCompactionContextContribution;
use codex_extension_api::TurnInputContribution;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::PrivateSessionEvent;
use codex_protocol::protocol::PrivateSessionEventPayload;
use codex_protocol::protocol::RawResponseItemEvent;
use codex_utils_output_truncation::TruncationPolicy;
use pretty_assertions::assert_eq;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;

#[path = "publication_integration_tests.rs"]
mod integration_tests;

fn empty_inventory(server: &str) -> ResponseItemEnvelope {
    ResponseItemEnvelope::new(ContextualUserFragment::into(McpServerUseInstructions::new(
        codex_mcp::McpServerKey::unscoped(server),
        "[]".to_string(),
    )))
}

#[tokio::test]
async fn accepted_transcript_publication_enqueues_after_flush_even_without_receipt_waiter() {
    for phase in [
        AppendGate::BeforeCommit,
        AppendGate::AfterCommit,
        AppendGate::AmbiguousFailure,
        AppendGate::BeforeFlush,
        AppendGate::FlushFailure,
    ] {
        let (mut session, store, release) = gated_session(phase).await;
        let (sender, events) = async_channel::unbounded();
        Arc::get_mut(&mut session)
            .expect("no accepted worker yet")
            .tx_event = sender;
        let (parent_sender, parent_events) = async_channel::unbounded();
        session
            .parent_observer_event_tx
            .set(parent_sender)
            .expect("observer is bound before publication");
        let turn = session.new_default_turn().await;
        let mut passive_final_activity = session.subscribe_passive_final_delivery_activity();
        let item = codex_protocol::models::ResponseItem::AgentMessage {
            id: Some(codex_protocol::ResponseItemId::with_suffix(
                "amsg", "accepted",
            )),
            author: "/root".into(),
            recipient: "/root/worker".into(),
            content: vec![
                codex_protocol::models::AgentMessageInputContent::InputText {
                    text: "accepted transcript".into(),
                },
            ],
            internal_chat_message_metadata_passthrough: None,
        };
        let batch = session
            .conversation_publication_batch(
                &turn.sub_id,
                vec![RolloutItem::ResponseItem(item.clone().into())],
                std::slice::from_ref(&item),
            )
            .await;
        let expected = batch.events.clone();
        let expected_parent = (turn.sub_id.clone(), session.thread_id, item.clone());
        let installed = Arc::new(AtomicUsize::new(0));
        let install = Arc::clone(&installed);
        let permit = session
            .acquire_history_publication_barrier()
            .await
            .expect("barrier");
        let receipt = session
            .dispatch_history_publication_with_events(
                permit,
                batch,
                Vec::new(),
                /*acknowledgement*/ None,
                move |_| {
                    install.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("accepted");
        tokio::time::timeout(Duration::from_secs(5), async {
            while store.gate_polls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker reached gate");
        assert!(
            events.try_recv().is_err(),
            "no event before canonical flush"
        );
        assert!(
            parent_events.try_recv().is_err(),
            "no observer event before canonical flush"
        );
        assert_eq!(installed.load(Ordering::SeqCst), 0);
        drop(receipt);
        release.send(()).expect("worker retained ownership");
        tokio::time::timeout(Duration::from_secs(5), session.await_history_publication())
            .await
            .expect("accepted publication finishes without a waiter");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), passive_final_activity.changed())
                .await
                .is_err(),
            "ordinary publication must not signal passive-final sleep activity"
        );
        let succeeded = !matches!(
            phase,
            AppendGate::AmbiguousFailure | AppendGate::FlushFailure
        );
        assert_eq!(installed.load(Ordering::SeqCst), usize::from(succeeded));
        assert_eq!(store.appends.load(Ordering::SeqCst), 1);
        assert_eq!(session.check_history_publication().is_ok(), succeeded);
        assert_eq!(session.submission_admission.requires_reload(), !succeeded);
        assert_eq!(
            session.submission_admission.check_ready().is_ok(),
            succeeded
        );
        if !succeeded {
            assert!(session.acquire_history_publication_barrier().await.is_err());
            assert!(
                session
                    .inject_client_response_items(vec![item], &turn)
                    .await
                    .is_err()
            );
            assert_eq!(store.appends.load(Ordering::SeqCst), 1);
        }
        let actual = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_value(actual).expect("events"),
            serde_json::to_value(if succeeded { expected } else { Vec::new() }).expect("expected"),
        );
        let observed =
            std::iter::from_fn(|| parent_events.try_recv().ok())
                .map(|event| {
                    let Event {
                        id,
                        msg:
                            EventMsg::PrivateSessionEvent(PrivateSessionEvent {
                                thread_id,
                                event:
                                    PrivateSessionEventPayload::RecordedItem(RawResponseItemEvent {
                                        item,
                                    }),
                            }),
                    } = event
                    else {
                        panic!("expected a recorded private response item");
                    };
                    (id, thread_id, item)
                })
                .collect::<Vec<_>>();
        assert_eq!(
            observed,
            if succeeded {
                vec![expected_parent]
            } else {
                Vec::new()
            },
        );
    }
}

#[tokio::test]
async fn transcript_publication_receipt_does_not_require_a_connected_event_reader() {
    let (mut session, store, release) = gated_session(AppendGate::BeforeCommit).await;
    let (sender, events) = async_channel::unbounded();
    drop(events);
    Arc::get_mut(&mut session).expect("no worker").tx_event = sender;
    let turn = session.new_default_turn().await;
    let item = empty_inventory("closed reader");
    let batch = session
        .conversation_publication_batch(
            &turn.sub_id,
            vec![RolloutItem::ResponseItem(item.clone())],
            std::slice::from_ref(&item.item),
        )
        .await;
    let permit = session
        .acquire_history_publication_barrier()
        .await
        .expect("barrier");
    let receipt = session
        .dispatch_history_publication_with_events(
            permit,
            batch,
            Vec::new(),
            /*acknowledgement*/ None,
            |_| (),
        )
        .expect("accepted");
    release.send(()).expect("release append");
    tokio::time::timeout(Duration::from_secs(5), session.publication_result(receipt))
        .await
        .expect("publication finishes")
        .expect("canonical success");
    assert_eq!(store.appends.load(Ordering::SeqCst), 1);
    assert!(session.check_history_publication().is_ok());
}

#[tokio::test]
async fn queued_prompt_receipt_survives_task_cancellation_and_requires_canonical_flush() {
    for phase in [AppendGate::BeforeFlush, AppendGate::FlushFailure] {
        let (session, store, release) = gated_session(phase).await;
        let turn = session.new_default_turn().await;
        let (permit, mut persisted) = session.register_queued_input_start(
            "queued-input",
            codex_protocol::protocol::AgentQueueTurnMetadata {
                queue_id: uuid::Uuid::now_v7().to_string(),
                source_thread_id: ThreadId::new(),
                response_handling: None,
            },
        );
        let resolution = session
            .capture_input_turn_admission_resolution(turn.sub_id.clone(), turn.root_turn_id());
        session.resolve_input_turn_admission("queued-input", resolution);
        permit.publish();
        let mut publication = Box::pin(session.record_prepared_conversation_items(
            &turn,
            turn.model_info(),
            vec![empty_inventory("queued prompt")],
            Vec::new(),
            /*acknowledgement*/ None,
            crate::session::transcript_publication::ConversationBoundary::Prompt {
                presentation: None,
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(futures::poll!(&mut publication).is_pending());
                if store.gate_polls.load(Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("canonical writer reached flush");
        assert!(futures::poll!(&mut persisted).is_pending());
        drop(publication);
        release
            .send(())
            .expect("writer retained ownership after cancellation");
        let receipt = tokio::time::timeout(Duration::from_secs(5), persisted)
            .await
            .expect("receipt settles");
        assert_eq!(
            receipt.is_ok_and(|result| result.is_ok()),
            phase == AppendGate::BeforeFlush
        );
        session.await_history_publication().await;
        assert_eq!(store.appends.load(Ordering::SeqCst), 1);
        assert_eq!(
            session.check_history_publication().is_ok(),
            phase == AppendGate::BeforeFlush
        );
    }
}

async fn gated_session(
    phase: AppendGate,
) -> (Arc<Session>, Arc<GatedAppendStore>, oneshot::Sender<()>) {
    let (mut session, _) = make_session_and_context().await;
    let (release, gate) = oneshot::channel();
    let store = Arc::new(GatedAppendStore {
        inner: InMemoryThreadStore::default(),
        phase,
        release: AsyncMutex::new(Some(gate)),
        appends: AtomicUsize::new(0),
        gate_polls: AtomicUsize::new(0),
        writer: Semaphore::new(/*permits*/ 1),
    });
    let config = session.get_config().await;
    session.services.live_thread = Some(
        LiveThread::create(
            store.clone(),
            CreateThreadParams {
                last_inherited_turn_id: None,
                attached_thread: false,
                creator_user_id: None,
                creator_account_id: None,
                session_id: session.session_id(),
                thread_id: session.thread_id,
                extra_config: None,
                forked_from_id: None,
                parent_thread_id: None,
                source: SessionSource::Exec,
                thread_source: None,
                originator: "publication-test".to_string(),
                base_instructions: BaseInstructions::default(),
                dynamic_tools: Vec::new(),
                selected_capability_roots: Vec::new(),
                multi_agent_version: None,
                history_mode: ThreadHistoryMode::Legacy,
                subagent_history_start_ordinal: None,
                history_base: None,
                inherited_history_visibility: Default::default(),
                initial_window_id: codex_protocol::ContextWindowId::new_uuid_v7(),
                runtime_workspace_roots: None,
                metadata: ThreadPersistenceMetadata {
                    cwd: Some(config.cwd.to_path_buf()),
                    model_provider: config.model_provider_id.clone(),
                    memory_mode: ThreadMemoryMode::Disabled,
                },
            },
        )
        .await
        .expect("create thread"),
    );
    (Arc::new(session), store, release)
}

#[tokio::test]
async fn cancelled_checkpoint_waiter_cannot_strand_goal_lease_or_reappend_committed_batch() {
    for phase in [
        AppendGate::BeforeCommit,
        AppendGate::AfterCommit,
        AppendGate::AmbiguousFailure,
        AppendGate::BeforeFlush,
        AppendGate::FlushFailure,
    ] {
        let (session, store, release) = gated_session(phase).await;
        let goal = Arc::new(Semaphore::new(/*permits*/ 1));
        let lease = goal.clone().acquire_owned().await.expect("goal lease");
        let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        let (_, acknowledgement) =
            TurnInputContribution::with_acknowledgement(Vec::new(), move || {
                observed.fetch_add(1, Ordering::SeqCst);
            })
            .into_parts();
        let mut envelope = empty_inventory("publication");
        envelope.metadata = Some(codex_history::CodexHarnessMetadata {
            history_sequence: Some(1),
            sampled_through_sequence: Some(0),
            ..Default::default()
        });
        let expected = envelope.clone();
        let receiver = session
            .dispatch_history_publication(
                permit,
                vec![RolloutItem::ResponseItem(envelope.clone())],
                vec![
                    PostCompactionContextContribution::with_lease_and_validation(
                        Vec::new(),
                        lease,
                        || true,
                    ),
                ],
                acknowledgement,
                move |state| {
                    state
                        .history
                        .record_annotated_items(&mut [envelope], TruncationPolicy::Tokens(1000))
                },
            )
            .expect("dispatch");
        tokio::time::timeout(Duration::from_secs(5), async {
            while store.gate_polls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("append reached gate");
        drop(receiver);
        let mut second_goal = Box::pin(goal.acquire());
        assert!(futures::poll!(second_goal.as_mut()).is_pending());
        release.send(()).expect("worker owns append");
        // No explicit drain or subsequent history write drives the predecessor.
        let _second_goal = tokio::time::timeout(Duration::from_secs(5), second_goal)
            .await
            .expect("goal mutation unblocked")
            .expect("goal semaphore");
        assert_eq!(store.appends.load(Ordering::SeqCst), 1);
        let succeeded = !matches!(
            phase,
            AppendGate::AmbiguousFailure | AppendGate::FlushFailure
        );
        assert_eq!(count.load(Ordering::SeqCst), usize::from(succeeded));
        assert_eq!(
            session.clone_history().await.annotated_items(),
            if succeeded {
                std::slice::from_ref(&expected)
            } else {
                &[]
            }
        );
        assert_eq!(session.check_history_publication().is_ok(), succeeded);
        if !succeeded {
            let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
            assert!(
                session
                    .dispatch_history_publication(
                        permit,
                        Vec::new(),
                        Vec::new(),
                        /*acknowledgement*/ None,
                        |_| ()
                    )
                    .is_err()
            );
            assert_eq!(store.appends.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn cancellation_before_dispatch_does_not_append_or_acknowledge() {
    let (session, store, _release) = gated_session(AppendGate::BeforeCommit).await;
    let turn = session.new_default_turn().await;
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    let (_, acknowledgement) = TurnInputContribution::with_acknowledgement(Vec::new(), move || {
        observed.fetch_add(1, Ordering::SeqCst);
    })
    .into_parts();
    let mut publication = Box::pin(session.record_durable_context_items(
        &turn,
        turn.model_info(),
        vec![empty_inventory("publication").item],
        acknowledgement,
    ));
    assert!(futures::poll!(publication.as_mut()).is_pending());
    drop(publication);
    drop(permit);
    session.await_history_publication().await;
    assert_eq!(store.appends.load(Ordering::SeqCst), 0);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(session.clone_history().await.annotated_items().is_empty());
}

#[tokio::test]
async fn closing_drains_accepted_work_and_rejects_later_publication() {
    let (session, store, release) = gated_session(AppendGate::BeforeFlush).await;
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    let receiver = session
        .dispatch_history_publication(
            permit,
            vec![RolloutItem::ResponseItem(empty_inventory("publication"))],
            Vec::new(),
            /*acknowledgement*/ None,
            |_| (),
        )
        .expect("dispatch");
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.gate_polls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("flush reached gate");
    let mut closing = Box::pin(session.close_history_publication());
    assert!(futures::poll!(closing.as_mut()).is_pending());
    release.send(()).expect("release flush");
    tokio::time::timeout(Duration::from_secs(5), closing)
        .await
        .expect("close drains worker");
    assert!(receiver.await.expect("completion").is_ok());
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    assert!(
        session
            .dispatch_history_publication(
                permit,
                Vec::new(),
                Vec::new(),
                /*acknowledgement*/ None,
                |_| (),
            )
            .is_err()
    );
    assert_eq!(store.appends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn panicked_worker_leaves_sticky_failure_and_never_acknowledges() {
    let (session, store, release) = gated_session(AppendGate::BeforeCommit).await;
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    let (_, acknowledgement) = TurnInputContribution::with_acknowledgement(Vec::new(), move || {
        observed.fetch_add(1, Ordering::SeqCst);
    })
    .into_parts();
    let receiver = session
        .dispatch_history_publication(
            permit,
            vec![RolloutItem::ResponseItem(empty_inventory("publication"))],
            Vec::new(),
            acknowledgement,
            |_| -> () { panic!("installation abandoned") },
        )
        .expect("dispatch");
    release.send(()).expect("release append");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), session.publication_result(receiver))
            .await
            .expect("lost completion observed")
            .is_err()
    );
    assert!(session.check_history_publication().is_err());
    assert!(session.submission_admission.requires_reload());
    assert!(session.submission_admission.check_ready().is_err());
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(store.appends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalidated_goal_lease_is_rejected_before_append() {
    let (session, store, _release) = gated_session(AppendGate::BeforeCommit).await;
    let goal = Arc::new(codex_extension_api::ActiveGoalObjective::default());
    let generation = goal.set_enabled(true).expect("enable");
    let validation_goal = Arc::clone(&goal);
    let contribution =
        PostCompactionContextContribution::with_lease_and_validation(Vec::new(), (), move || {
            validation_goal.enabled() && validation_goal.generation() == generation
        });
    goal.set_enabled(false).expect("disable");
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    assert!(
        session
            .dispatch_history_publication(
                permit,
                vec![RolloutItem::ResponseItem(empty_inventory("publication"))],
                vec![contribution],
                /*acknowledgement*/ None,
                |_| (),
            )
            .is_err()
    );
    assert_eq!(store.appends.load(Ordering::SeqCst), 0);
    assert!(session.clone_history().await.annotated_items().is_empty());
    assert!(session.check_history_publication().is_ok());
    assert!(session.submission_admission.check_ready().is_ok());
}

#[tokio::test]
async fn accepted_worker_does_not_keep_session_alive() {
    let (session, store, release) = gated_session(AppendGate::BeforeCommit).await;
    let weak = Arc::downgrade(&session);
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    let receiver = session
        .dispatch_history_publication(
            permit,
            vec![RolloutItem::ResponseItem(empty_inventory("publication"))],
            Vec::new(),
            /*acknowledgement*/ None,
            |_| (),
        )
        .expect("dispatch");
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.gate_polls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("append reached gate");
    drop(session);
    assert!(weak.upgrade().is_none());
    release.send(()).expect("worker alive without session");
    tokio::time::timeout(Duration::from_secs(5), receiver)
        .await
        .expect("worker finishes")
        .expect("result channel")
        .expect("publication");
}

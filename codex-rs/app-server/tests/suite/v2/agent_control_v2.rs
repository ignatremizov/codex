use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_models_cache;
use app_test_support::write_models_cache_with_models;
use codex_app_server_protocol::AgentControlAction;
use codex_app_server_protocol::AgentControlOutcome;
use codex_app_server_protocol::AgentControlParams;
use codex_app_server_protocol::AgentControlResponse;
use codex_app_server_protocol::AgentFinalResponseHandling;
use codex_app_server_protocol::AgentForkMode;
use codex_app_server_protocol::AgentInputOutcome;
use codex_app_server_protocol::AgentObservationBinding;
use codex_app_server_protocol::AgentObservationMode;
use codex_app_server_protocol::AgentQueueDeleteParams;
use codex_app_server_protocol::AgentQueueDeleteResponse;
use codex_app_server_protocol::AgentQueueEntry;
use codex_app_server_protocol::AgentQueueListParams;
use codex_app_server_protocol::AgentQueueListResponse;
use codex_app_server_protocol::AgentQueueTurnMetadata;
use codex_app_server_protocol::AgentReplyRouteMode;
use codex_app_server_protocol::AgentResponseHandling;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::ThreadArchiveParams;
use codex_app_server_protocol::ThreadArchiveResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartedNotification;
use codex_app_server_protocol::UserAgentControlAction as AuditAgentControlAction;
use codex_app_server_protocol::UserAgentControlStatus;
use codex_app_server_protocol::UserInput;
use codex_app_server_protocol::WarningNotification;
use codex_features::Feature;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::AgentResponseFinalDelivery;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SubAgentSource;
use codex_thread_store::InMemoryThreadStore;
use codex_thread_store::InMemoryThreadStoreFailure;
use core_test_support::responses;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::oneshot;
use tokio::time::timeout;

const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(10);

fn agent_control_outcome(response: AgentControlResponse) -> AgentControlOutcome {
    assert_eq!(response.audit_warning, None);
    response.outcome
}

async fn wait_for_thread_turn_completed(app: &mut TestAppServer, thread_id: &str) -> Result<()> {
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: TurnCompletedNotification =
                app.read_notification("turn/completed").await?;
            if completed.thread_id == thread_id {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await?
}

#[tokio::test]
async fn user_control_audit_does_not_finish_an_active_source_turn() -> Result<()> {
    const SOURCE_PROMPT: &str = "keep the source turn active during user control";

    let (server, _) = start_streaming_sse_server(Vec::new()).await;
    let (finish_tx, finish_rx) = oneshot::channel();
    let mut source_turn = server
        .mount_response(
            |request| request.body_contains_text(SOURCE_PROMPT),
            vec![
                StreamingSseChunk {
                    gate: None,
                    body: responses::sse(vec![responses::ev_response_created(
                        "resp-active-user-control-source",
                    )]),
                },
                StreamingSseChunk {
                    gate: Some(finish_rx),
                    body: responses::sse(vec![
                        responses::ev_assistant_message(
                            "msg-active-user-control-source",
                            "source turn completed",
                        ),
                        responses::ev_completed("resp-active-user-control-source"),
                    ]),
                },
            ],
        )
        .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;
    let started: codex_app_server_protocol::TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: root.thread.id.clone(),
                input: vec![UserInput::Text {
                    text: SOURCE_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let request = timeout(DEFAULT_READ_TIMEOUT, source_turn.wait_for_request()).await?;
    assert!(request.body_contains_text(SOURCE_PROMPT));

    let close_request_id = app
        .send_raw_request(
            "agent/control",
            Some(serde_json::to_value(AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("1".to_string()),
                action: AgentControlAction::Close {
                    target: "1".to_string(),
                    response_handling: None,
                },
            })?),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(close_request_id))
        .await?;
    assert!(error.error.message.contains("cannot close itself"));

    let audit = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                app.read_notification("item/completed").await?;
            if matches!(
                completed.item.payload,
                ThreadItemPayload::UserAgentControl {
                    action: AuditAgentControlAction::Close,
                    ..
                }
            ) {
                return Ok::<_, anyhow::Error>(completed);
            }
        }
    })
    .await??;
    assert_eq!(audit.thread_id, root.thread.id);
    // Audit belongs to the active source turn, but does not finish its model invocation.
    assert_eq!(audit.turn_id, started.turn.id);
    let read_request_id = app
        .send_thread_read_request(ThreadReadParams {
            thread_id: root.thread.id.clone(),
            include_turns: false,
        })
        .await?;
    let read_response: ThreadReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(read_request_id)).await??;
    assert!(matches!(
        read_response.thread.status,
        ThreadStatus::Active { .. }
    ));

    finish_tx
        .send(())
        .expect("release the original source turn");
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: TurnCompletedNotification =
                app.read_notification("turn/completed").await?;
            if completed.thread_id == root.thread.id {
                assert_eq!(completed.turn.id, started.turn.id);
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    assert_eq!(server.requests().await.len(), 1);
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn child_can_prompt_and_observe_main_but_cannot_close_it_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        child_can_prompt_and_observe_main_but_cannot_close_it(multi_agent_v2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn user_reply_route_changes_are_persistent_and_audited_for_v1() -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::MultiAgentV2)
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle V1 child");
    };

    let sibling: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: None,
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: sibling_id,
        ..
    } = agent_control_outcome(sibling)
    else {
        panic!("spawn sibling");
    };
    for recipient in [None, Some(sibling_id)] {
        let expected_recipient = recipient.as_ref().unwrap_or(&root.thread.id);
        for (mode, previous_mode, expected_target_messages) in [
            (AgentReplyRouteMode::Enabled, None, true),
            (
                AgentReplyRouteMode::Disabled,
                Some(AgentReplyRouteMode::Enabled),
                false,
            ),
        ] {
            let response: AgentControlResponse = app
                .request(|request_id| ClientRequest::AgentControl {
                    request_id,
                    params: AgentControlParams {
                        source_thread_id: root.thread.id.clone(),
                        authored_selector: Some("2".to_string()),
                        action: AgentControlAction::ReplyRoute {
                            target: target_thread_id.clone(),
                            recipient: recipient.clone(),
                            mode,
                        },
                    },
                })
                .await?;
            assert_eq!(
                agent_control_outcome(response),
                AgentControlOutcome::ReplyRouteChanged {
                    target_thread_id: target_thread_id.clone(),
                    recipient_thread_id: expected_recipient.clone(),
                    previous_mode,
                    mode,
                }
            );

            let audit = timeout(DEFAULT_READ_TIMEOUT, async {
                loop {
                    let completed: ItemCompletedNotification =
                        app.read_notification("item/completed").await?;
                    if matches!(
                        &completed.item.payload,
                        ThreadItemPayload::UserAgentControl {
                            action: AuditAgentControlAction::ReplyRoute,
                            target_thread_id: Some(audit_target),
                            reply_recipient_thread_id: Some(audit_recipient),
                            target_messages: Some(audit_target_messages),
                            ..
                        } if audit_target == &target_thread_id
                            && audit_recipient == expected_recipient
                            && *audit_target_messages == expected_target_messages
                    ) {
                        return Ok::<_, anyhow::Error>(completed);
                    }
                }
            })
            .await??;
            assert!(matches!(
                audit.item.payload,
                ThreadItemPayload::UserAgentControl {
                    status: UserAgentControlStatus::Succeeded,
                    ..
                }
            ));
        }
    }
    Ok(())
}

#[tokio::test]
async fn user_reply_route_rejects_v2_targets_before_mutation() -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::MultiAgentV2)
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle V2 child");
    };

    let request_id = app
        .send_raw_request(
            "agent/control",
            Some(serde_json::to_value(AgentControlParams {
                source_thread_id: root.thread.id,
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::ReplyRoute {
                    target: target_thread_id,
                    recipient: None,
                    mode: AgentReplyRouteMode::Enabled,
                },
            })?),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(request_id))
        .await?;
    assert!(
        error
            .error
            .message
            .contains("V2 targets use native inter-agent messaging")
    );
    Ok(())
}

#[tokio::test]
async fn user_control_fork_modes_cross_the_app_server_boundary_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        user_control_fork_modes_cross_the_app_server_boundary(multi_agent_v2).await?;
    }
    Ok(())
}

async fn user_control_fork_modes_cross_the_app_server_boundary(multi_agent_v2: bool) -> Result<()> {
    const OLD_PARENT_PROMPT: &str = "old parent turn outside the bounded fork";
    const RECENT_PARENT_PROMPT: &str = "recent parent turn inside every fork";
    const BOUNDED_CHILD_PROMPT: &str = "inspect the bounded user-controlled fork";
    const FULL_CHILD_PROMPT: &str = "inspect the full user-controlled fork";

    let server = responses::start_mock_server().await;
    let mut turn_mocks = Vec::new();
    for (prompt, response_id) in [
        (OLD_PARENT_PROMPT, "resp-user-fork-old-parent"),
        (RECENT_PARENT_PROMPT, "resp-user-fork-recent-parent"),
        (BOUNDED_CHILD_PROMPT, "resp-user-fork-bounded-child"),
        (FULL_CHILD_PROMPT, "resp-user-fork-full-child"),
    ] {
        turn_mocks.push(
            responses::mount_sse_once_match(
                &server,
                move |request: &wiremock::Request| responses::body_contains(request, prompt),
                responses::sse(vec![
                    responses::ev_response_created(response_id),
                    responses::ev_assistant_message(
                        &format!("{response_id}-message"),
                        &format!("{prompt} completed"),
                    ),
                    responses::ev_completed(response_id),
                ]),
            )
            .await,
        );
    }

    let codex_home = TempDir::new()?;
    let mut config = MockResponsesConfig::new(&server.uri());
    if multi_agent_v2 {
        config = config.enable_feature(Feature::MultiAgentV2);
    }
    config.write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;

    for prompt in [OLD_PARENT_PROMPT, RECENT_PARENT_PROMPT] {
        app.start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: root.thread.id.clone(),
            input: vec![UserInput::Text {
                text: prompt.to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    }

    let invalid_fork_id = app
        .send_raw_request(
            "agent/control",
            Some(serde_json::to_value(AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::LastNTurns { turns: 0 },
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            })?),
        )
        .await?;
    let invalid_fork = app
        .read_stream_until_error_message(RequestId::Integer(invalid_fork_id))
        .await?;
    assert!(
        invalid_fork
            .error
            .message
            .contains("last-N agent forks require a positive turn count")
    );

    let bounded: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::LastNTurns { turns: 1 },
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: bounded_thread_id,
        agent_ref: bounded_ref,
        ..
    } = agent_control_outcome(bounded)
    else {
        panic!("bounded user-controlled fork should spawn");
    };
    assert_eq!(bounded_ref.as_deref(), Some("2"));
    // Capture both forks from the same quiescent parent history. Running the
    // first child here lets its independently published completion hold the
    // parent's lifecycle lease while the second spawn is being admitted.
    let full: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::All,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: full_thread_id,
        agent_ref: full_ref,
        ..
    } = agent_control_outcome(full)
    else {
        panic!("full user-controlled fork should spawn");
    };
    assert_eq!(full_ref.as_deref(), Some("3"));
    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: bounded_thread_id,
        input: vec![UserInput::Text {
            text: BOUNDED_CHILD_PROMPT.to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: full_thread_id,
        input: vec![UserInput::Text {
            text: FULL_CHILD_PROMPT.to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;

    assert!(
        turn_mocks[0]
            .single_request()
            .body_contains_text(OLD_PARENT_PROMPT)
    );
    assert!(
        turn_mocks[1]
            .single_request()
            .body_contains_text(RECENT_PARENT_PROMPT)
    );
    let bounded_request = turn_mocks[2].single_request();
    assert!(bounded_request.body_contains_text(RECENT_PARENT_PROMPT));
    assert!(!bounded_request.body_contains_text(OLD_PARENT_PROMPT));
    let full_request = turn_mocks[3].single_request();
    assert!(full_request.body_contains_text(OLD_PARENT_PROMPT));
    assert!(full_request.body_contains_text(RECENT_PARENT_PROMPT));
    Ok(())
}

#[tokio::test]
async fn configured_role_user_dispatch_spawns_distinct_children_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        configured_role_user_dispatch_spawns_distinct_children(multi_agent_v2).await?;
    }
    Ok(())
}

async fn configured_role_user_dispatch_spawns_distinct_children(
    multi_agent_v2: bool,
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("reviewer.toml"),
        "model = \"gpt-5-role-override\"\nmodel_reasoning_effort = \"minimal\"\n",
    )?;
    let mut config = MockResponsesConfig::new(&server.uri()).with_extra_config(
        r#"
[agents.reviewer]
description = "Review changes"
config_file = "./reviewer.toml"
"#,
    );
    if multi_agent_v2 {
        config = config.enable_feature(Feature::MultiAgentV2);
    } else {
        config = config.disable_feature(Feature::MultiAgentV2);
    }
    config.write(codex_home.path())?;
    // The precedence fixture owns all three identities instead of relying on a changing catalog.
    write_models_cache_with_models(
        codex_home.path(),
        ["mock-model", "gpt-5-role-override", "gpt-5.4"]
            .into_iter()
            .map(|slug| {
                let mut model = model_info_from_slug(slug);
                model.visibility = ModelVisibility::List;
                model.default_reasoning_level = Some(ReasoningEffort::Medium);
                model.supported_reasoning_levels = [
                    ReasoningEffort::Minimal,
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ]
                .into_iter()
                .map(|effort| ReasoningEffortPreset {
                    description: effort.to_string(),
                    effort,
                })
                .collect();
                model
            })
            .collect(),
    )
    .await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;

    let mut spawned = Vec::new();
    for expected_ref in ["2", "3"] {
        let task = (expected_ref == "2").then(|| "backend/review".to_string());
        let expected_task_path = task.as_ref().map(|task| format!("/root/{task}"));
        let response: AgentControlResponse = app
            .request(|request_id| ClientRequest::AgentControl {
                request_id,
                params: AgentControlParams {
                    source_thread_id: root.thread.id.clone(),
                    authored_selector: Some("reviewer".to_string()),
                    action: AgentControlAction::Spawn {
                        task: task.clone(),
                        role: Some("reviewer".to_string()),
                        model: Some("gpt-5.4".to_string()),
                        reasoning_effort: Some(ReasoningEffort::High),
                        input: None,
                        fork_mode: AgentForkMode::None,
                        response_handling: Some(AgentResponseHandling::Presentation),
                    },
                },
            })
            .await?;
        let AgentControlOutcome::Spawned {
            target_thread_id,
            agent_ref,
            task_path,
            ..
        } = agent_control_outcome(response)
        else {
            panic!("configured-role dispatch should spawn");
        };
        assert_eq!(agent_ref.as_deref(), Some(expected_ref));
        assert_eq!(task_path, expected_task_path);
        let audit = timeout(DEFAULT_READ_TIMEOUT, async {
            loop {
                let completed: ItemCompletedNotification =
                    app.read_notification("item/completed").await?;
                if matches!(
                    completed.item.payload,
                    ThreadItemPayload::UserAgentControl {
                        action: AuditAgentControlAction::Spawn,
                        target_thread_id: Some(ref audit_target_thread_id),
                        ..
                    } if audit_target_thread_id == &target_thread_id
                ) {
                    return Ok::<_, anyhow::Error>(completed.item);
                }
            }
        })
        .await??;
        assert!(matches!(
            audit.payload,
            ThreadItemPayload::UserAgentControl {
                model: Some(ref model),
                reasoning_effort: Some(ReasoningEffort::High),
                task: ref audit_task,
                task_path: ref audit_task_path,
                ..
            } if model == "gpt-5.4"
                && audit_task == &task
                && audit_task_path == &expected_task_path
        ));
        if multi_agent_v2 {
            let closed: AgentControlResponse = app
                .request(|request_id| ClientRequest::AgentControl {
                    request_id,
                    params: AgentControlParams {
                        source_thread_id: root.thread.id.clone(),
                        authored_selector: Some(expected_ref.to_string()),
                        action: AgentControlAction::Close {
                            target: expected_ref.to_string(),
                            response_handling: None,
                        },
                    },
                })
                .await?;
            assert_eq!(
                agent_control_outcome(closed),
                AgentControlOutcome::Closed {
                    target_thread_id: target_thread_id.clone(),
                }
            );
            let resumed: AgentControlResponse = app
                .request(|request_id| ClientRequest::AgentControl {
                    request_id,
                    params: AgentControlParams {
                        source_thread_id: root.thread.id.clone(),
                        authored_selector: Some(expected_ref.to_string()),
                        action: AgentControlAction::Resume {
                            task: None,
                            target: expected_ref.to_string(),
                            response_handling: Some(AgentResponseHandling::Presentation),
                        },
                    },
                })
                .await?;
            assert!(matches!(
                agent_control_outcome(resumed),
                AgentControlOutcome::Resumed {
                    target_thread_id: ref resumed_thread_id,
                    task_path: ref resumed_task_path,
                    ..
                } if resumed_thread_id == &target_thread_id
                    && resumed_task_path == &expected_task_path
            ));
        }
        let resumed: ThreadResumeResponse = app
            .request(|request_id| ClientRequest::ThreadResume {
                request_id,
                params: ThreadResumeParams {
                    thread_id: target_thread_id.clone(),
                    exclude_turns: true,
                    ..Default::default()
                },
            })
            .await?;
        assert_eq!(resumed.model, "gpt-5.4");
        assert_eq!(resumed.reasoning_effort, Some(ReasoningEffort::High));
        spawned.push(target_thread_id);
    }
    assert_ne!(spawned[0], spawned[1]);
    for thread_id in spawned {
        let read: ThreadReadResponse = app
            .request(|request_id| ClientRequest::ThreadRead {
                request_id,
                params: ThreadReadParams {
                    thread_id,
                    include_turns: false,
                },
            })
            .await?;
        assert_eq!(read.thread.agent_role.as_deref(), Some("reviewer"));
    }
    Ok(())
}

async fn child_can_prompt_and_observe_main_but_cannot_close_it(multi_agent_v2: bool) -> Result<()> {
    const MAIN_PROMPT: &str = "reply to the user-authored child-to-Main prompt";

    let server = responses::start_mock_server().await;
    let main_turn = responses::mount_sse_once_match_with_delay(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, MAIN_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-child-to-main"),
            responses::ev_assistant_message("msg-child-to-main", "Main received the prompt"),
            responses::ev_completed("resp-child-to-main"),
        ]),
        Duration::from_secs(/*secs*/ 2),
    )
    .await;
    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config.write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let main = app.start_thread(ThreadStartParams::default()).await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: main.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: child_thread_id,
        ..
    } = agent_control_outcome(spawned)
    else {
        panic!("idle child should spawn");
    };

    let prompted: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: child_thread_id.clone(),
                authored_selector: Some("mAiN".to_string()),
                action: AgentControlAction::Prompt {
                    target: "mAiN".to_string(),
                    input: vec![UserInput::Text {
                        text: MAIN_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                    response_handling: Some(AgentResponseHandling::Wake),
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(prompted),
        AgentControlOutcome::Prompted {
            ref target_thread_id,
            ..
        } if target_thread_id == &main.thread.id
    ));
    let prompt_audit = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                app.read_notification("item/completed").await?;
            if matches!(
                completed.item.payload,
                ThreadItemPayload::UserAgentControl {
                    action: AuditAgentControlAction::Prompt,
                    ..
                }
            ) {
                return Ok::<_, anyhow::Error>(completed.item);
            }
        }
    })
    .await??;
    assert!(matches!(
        prompt_audit.payload,
        ThreadItemPayload::UserAgentControl {
            authored_selector: Some(ref selector),
            target_thread_id: Some(ref target_thread_id),
            agent_ref: Some(ref agent_ref),
            nickname: Some(ref nickname),
            status: UserAgentControlStatus::Succeeded,
            ..
        } if selector == "mAiN"
            && target_thread_id == &main.thread.id
            && agent_ref == "1"
            && nickname.as_str() == codex_protocol::MAIN_AGENT_NICKNAME
    ));

    let observed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: child_thread_id.clone(),
                authored_selector: Some("MAIN".to_string()),
                action: AgentControlAction::Observe {
                    target: "MAIN".to_string(),
                    response_handling: AgentObservationMode::Presentation,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(observed),
        AgentControlOutcome::Observed {
            target_thread_id: main.thread.id.clone(),
            previous_response_handling: AgentFinalResponseHandling::Wake,
            response_handling: AgentFinalResponseHandling::Presentation,
            binding: AgentObservationBinding::ActiveTurn,
        }
    );

    let close_request_id = app
        .send_raw_request(
            "agent/control",
            Some(serde_json::to_value(AgentControlParams {
                source_thread_id: child_thread_id,
                authored_selector: Some("main".to_string()),
                action: AgentControlAction::Close {
                    target: "main".to_string(),
                    response_handling: None,
                },
            })?),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(close_request_id))
        .await?;
    assert!(error.error.message.contains("cannot close Main"));
    main_turn.single_request();
    Ok(())
}

#[tokio::test]
async fn user_control_reserved_prompt_consumes_v1_spawn_reservation() -> Result<()> {
    const PROMPT: &str = "first prompt authored inside the idle V1 child";
    const ROOT_CHECK_PROMPT: &str = "check the V1 source context";

    let server = responses::start_mock_server().await;
    let child_turn = responses::mount_sse_once_match_with_delay(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-v1-first-prompt"),
            responses::ev_assistant_message(
                "msg-user-control-v1-first-prompt",
                "V1 first prompt done",
            ),
            responses::ev_completed("resp-user-control-v1-first-prompt"),
        ]),
        Duration::from_secs(/*secs*/ 2),
    )
    .await;
    let root_check_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ROOT_CHECK_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-v1-root-check"),
            responses::ev_assistant_message(
                "msg-user-control-v1-root-check",
                "V1 source context checked",
            ),
            responses::ev_completed("resp-user-control-v1-root-check"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::MultiAgentV2)
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Wake),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id,
        agent_ref,
        nickname,
        ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle V1 child");
    };
    let agent_ref = agent_ref.expect("V1 child should have a durable agent ref");
    let nickname = nickname.expect("V1 child should have a durable nickname");

    let prompted: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: None,
                action: AgentControlAction::ReservedPrompt {
                    target: target_thread_id.clone(),
                    input: vec![UserInput::Text {
                        text: PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(prompted),
        AgentControlOutcome::ReservedPrompted {
            target_thread_id: ref prompted_thread_id,
            ..
        } if prompted_thread_id == &target_thread_id
    ));

    let observed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::Observe {
                    target: target_thread_id.clone(),
                    response_handling: AgentObservationMode::Passive,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(observed),
        AgentControlOutcome::Observed {
            target_thread_id: target_thread_id.clone(),
            previous_response_handling: AgentFinalResponseHandling::Wake,
            response_handling: AgentFinalResponseHandling::Passive,
            binding: AgentObservationBinding::ActiveTurn,
        }
    );

    let prompt_audit = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                app.read_notification("item/completed").await?;
            if matches!(
                completed.item.payload,
                ThreadItemPayload::UserAgentControl {
                    action: AuditAgentControlAction::Prompt,
                    ..
                }
            ) {
                return Ok::<_, anyhow::Error>(completed.item);
            }
        }
    })
    .await??;
    assert!(matches!(
        prompt_audit.payload,
        ThreadItemPayload::UserAgentControl {
            action: AuditAgentControlAction::Prompt,
            authored_selector: None,
            target_thread_id: Some(ref audited_thread_id),
            prompt_preview: Some(ref prompt_preview),
            observe_commentary: Some(false),
            final_response: Some(AgentResponseFinalDelivery::Wake),
            target_messages: Some(false),
            queue_input: Some(false),
            status: UserAgentControlStatus::Succeeded,
            ..
        } if audited_thread_id == &target_thread_id && prompt_preview == PROMPT
    ));

    let request = child_turn.single_request();
    assert!(request.body_contains_text(PROMPT));
    assert!(request.inputs_of_type("agent_message").is_empty());

    let _: codex_app_server_protocol::TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: root.thread.id.clone(),
                input: vec![UserInput::Text {
                    text: ROOT_CHECK_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let root_request = root_check_turn.single_request();
    let task_context = root_request
        .message_input_texts("user")
        .into_iter()
        .find(|text| text.contains("<user_agent_task>"))
        .expect("V1 source context should include the user-agent task");
    assert!(task_context.contains(&format!(r#""agent_id":"{target_thread_id}""#)));
    assert!(task_context.contains(&format!(r#""ref":"{agent_ref}""#)));
    assert!(task_context.contains(&format!(r#""nickname":"{nickname}""#)));
    assert!(!task_context.contains("\"agent_path\""));
    assert!(root_request.body_contains_text(PROMPT));
    Ok(())
}

#[tokio::test]
async fn commentary_presentation_keeps_user_task_context_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        commentary_presentation_keeps_user_task_context(multi_agent_v2).await?;
    }
    Ok(())
}

async fn commentary_presentation_keeps_user_task_context(multi_agent_v2: bool) -> Result<()> {
    const SPAWN_PROMPT: &str = "commentary task supplied while spawning";
    const SEED_PROMPT: &str = "seed the direct-prompt target";
    const DIRECT_PROMPT: &str = "commentary task supplied by direct prompt";
    const FIRST_PROMPT: &str = "commentary task supplied inside idle child";
    const ROOT_CHECK_PROMPT: &str = "inspect commentary task links";

    let (server, _) = start_streaming_sse_server(Vec::new()).await;
    let (release_spawn, spawn_gate) = oneshot::channel();
    let mut spawn_turn = server
        .mount_response(
            |request| request.body_contains_text(SPAWN_PROMPT),
            vec![StreamingSseChunk {
                gate: Some(spawn_gate),
                body: responses::sse(vec![
                    responses::ev_response_created("resp-commentary-task-spawn"),
                    responses::ev_assistant_message(
                        "msg-commentary-task-spawn",
                        "spawned commentary task done",
                    ),
                    responses::ev_completed("resp-commentary-task-spawn"),
                ]),
            }],
        )
        .await;
    let (release_seed, seed_gate) = oneshot::channel();
    let mut seed_turn = server
        .mount_response(
            |request| request.body_contains_text(SEED_PROMPT),
            vec![StreamingSseChunk {
                gate: Some(seed_gate),
                body: responses::sse(vec![
                    responses::ev_response_created("resp-commentary-task-seed"),
                    responses::ev_assistant_message(
                        "msg-commentary-task-seed",
                        "direct-prompt target seeded",
                    ),
                    responses::ev_completed("resp-commentary-task-seed"),
                ]),
            }],
        )
        .await;
    let mut direct_turn = server
        .mount_response(
            |request| request.body_contains_text(DIRECT_PROMPT),
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![
                    responses::ev_response_created("resp-commentary-task-direct"),
                    responses::ev_assistant_message(
                        "msg-commentary-task-direct",
                        "direct commentary task done",
                    ),
                    responses::ev_completed("resp-commentary-task-direct"),
                ]),
            }],
        )
        .await;
    let mut first_turn = server
        .mount_response(
            |request| request.body_contains_text(FIRST_PROMPT),
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![
                    responses::ev_response_created("resp-commentary-task-first"),
                    responses::ev_assistant_message(
                        "msg-commentary-task-first",
                        "first commentary task done",
                    ),
                    responses::ev_completed("resp-commentary-task-first"),
                ]),
            }],
        )
        .await;
    let mut root_check_turn = server
        .mount_response(
            |request| request.body_contains_text(ROOT_CHECK_PROMPT),
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![
                    responses::ev_response_created("resp-commentary-task-root-check"),
                    responses::ev_assistant_message(
                        "msg-commentary-task-root-check",
                        "commentary task links checked",
                    ),
                    responses::ev_completed("resp-commentary-task-root-check"),
                ]),
            }],
        )
        .await;

    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config.write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: Some(vec![UserInput::Text {
                        text: SPAWN_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }]),
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::CommentaryPresentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: spawned_target,
        ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn the prompted target");
    };

    let seeded: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: Some(vec![UserInput::Text {
                        text: SEED_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }]),
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: direct_target,
        ..
    } = agent_control_outcome(seeded)
    else {
        panic!("user control should spawn the direct-prompt target");
    };

    let idle: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::CommentaryPresentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: idle_target,
        ..
    } = agent_control_outcome(idle)
    else {
        panic!("user control should spawn the idle first-prompt target");
    };
    // This fixture tests task-context presentation, not spawn versus terminal
    // lifecycle contention. Finish creating siblings before releasing either
    // child response; a child TurnComplete alone does not drain parent delivery.
    timeout(DEFAULT_READ_TIMEOUT, spawn_turn.wait_for_request()).await?;
    timeout(DEFAULT_READ_TIMEOUT, seed_turn.wait_for_request()).await?;
    release_spawn
        .send(())
        .map_err(|_| anyhow::anyhow!("spawn response gate closed"))?;
    wait_for_thread_turn_completed(&mut app, spawned_target.as_str()).await?;
    release_seed
        .send(())
        .map_err(|_| anyhow::anyhow!("seed response gate closed"))?;
    wait_for_thread_turn_completed(&mut app, direct_target.as_str()).await?;

    let _: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(direct_target.clone()),
                action: AgentControlAction::Prompt {
                    target: direct_target.clone(),
                    input: vec![UserInput::Text {
                        text: DIRECT_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                    response_handling: Some(AgentResponseHandling::CommentaryPresentation),
                },
            },
        })
        .await?;
    wait_for_thread_turn_completed(&mut app, direct_target.as_str()).await?;

    let _: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: None,
                action: AgentControlAction::ReservedPrompt {
                    target: idle_target.clone(),
                    input: vec![UserInput::Text {
                        text: FIRST_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                },
            },
        })
        .await?;
    wait_for_thread_turn_completed(&mut app, idle_target.as_str()).await?;

    let checked: codex_app_server_protocol::TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: root.thread.id.clone(),
                input: vec![UserInput::Text {
                    text: ROOT_CHECK_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let root_request = timeout(DEFAULT_READ_TIMEOUT, root_check_turn.wait_for_request()).await?;
    assert!(root_request.body_contains_text("<user_agent_task>"));
    for prompt in [SPAWN_PROMPT, DIRECT_PROMPT, FIRST_PROMPT] {
        assert!(root_request.body_contains_text(prompt));
    }
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: TurnCompletedNotification =
                app.read_notification("turn/completed").await?;
            if completed.thread_id == root.thread.id && completed.turn.id == checked.turn.id {
                assert_eq!(
                    completed.turn.status,
                    codex_app_server_protocol::TurnStatus::Completed
                );
                break Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    timeout(DEFAULT_READ_TIMEOUT, direct_turn.wait_for_request()).await?;
    timeout(DEFAULT_READ_TIMEOUT, first_turn.wait_for_request()).await?;
    // Every one-shot route was observed; the total proves none was duplicated.
    assert_eq!(server.requests().await.len(), 5);
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn queued_prompt_waits_for_idle_target_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        for response_handling in [None, Some(AgentResponseHandling::Presentation)] {
            queued_prompt_waits_for_idle_target(multi_agent_v2, response_handling).await?;
        }
    }
    Ok(())
}

#[test_case(InMemoryThreadStoreFailure::SubAgentCompletionAppend; "append fails")]
#[test_case(InMemoryThreadStoreFailure::SubAgentCompletionPrefix; "partial prefix")]
#[test_case(InMemoryThreadStoreFailure::SubAgentCompletionPresentationFlush; "flush acknowledgement fails")]
#[tokio::test]
async fn queued_prompt_observation_failure_before_admission_requires_reload(
    failure: InMemoryThreadStoreFailure,
) -> Result<()> {
    const QUEUED_PROMPT: &str = "run the queued task with the reserved wake";
    const CHILD_RESULT: &str = "queued task completed under the reserved wake";

    let server = responses::start_mock_server().await;
    let child_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, QUEUED_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-queued-reserved-wake-child"),
            responses::ev_assistant_message("msg-queued-reserved-wake-child", CHILD_RESULT),
            responses::ev_completed("resp-queued-reserved-wake-child"),
        ]),
    )
    .await;
    let root_wake = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, CHILD_RESULT),
        responses::sse(vec![
            responses::ev_response_created("resp-queued-reserved-wake-root"),
            responses::ev_assistant_message(
                "msg-queued-reserved-wake-root",
                "reserved wake received",
            ),
            responses::ev_completed("resp-queued-reserved-wake-root"),
        ]),
    )
    .await;

    let store_id = uuid::Uuid::now_v7().to_string();
    let store = InMemoryThreadStore::for_id(store_id.clone());
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::MultiAgentV2)
        .with_root_config(&format!(
            r#"experimental_thread_store = {{ type = "in_memory", id = "{store_id}" }}"#
        ))
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Wake),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle V1 child");
    };

    // Observation admission is now an acknowledged canonical publication before target
    // submission, not a best-effort TurnStarted append. Failure must stop the queued dispatch.
    store
        .fail_observation_barrier_after(/*successful_barriers*/ 0, failure)
        .await;
    let queued: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::QueuedPrompt {
                    target: target_thread_id.clone(),
                    input: vec![UserInput::Text {
                        text: QUEUED_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    assert!(matches!(
        queued.outcome,
        AgentControlOutcome::Prompted {
            target_thread_id: ref prompted_thread_id,
            input_outcome: AgentInputOutcome::Queued,
            post_admission_warning: None,
            ..
        } if prompted_thread_id == &target_thread_id
    ));

    assert_failed_queue_publication_requires_reload(
        &mut app,
        &root.thread.id,
        "Queued submission stopped",
    )
    .await?;
    assert!(
        child_turn.requests().is_empty(),
        "failed observation admission must not submit the queued input"
    );
    assert!(
        root_wake.requests().is_empty(),
        "unacknowledged observation must not wake the source"
    );

    InMemoryThreadStore::remove_id(&store_id);
    Ok(())
}

#[test_case(InMemoryThreadStoreFailure::SubAgentCompletionAppend, "append"; "append fails")]
#[test_case(InMemoryThreadStoreFailure::SubAgentCompletionPrefix, "prefix"; "partial prefix")]
#[test_case(InMemoryThreadStoreFailure::SubAgentCompletionPresentationFlush, "flush"; "flush acknowledgement fails")]
#[tokio::test]
async fn queued_prompt_binding_failure_preserves_input_without_unacknowledged_handling(
    failure: InMemoryThreadStoreFailure,
    label: &str,
) -> Result<()> {
    let queued_prompt = format!("run queued task after {label} degradation");
    let child_result = format!("queued task completed after {label} degradation");
    let child_prompt_match = queued_prompt.clone();
    let root_result_match = child_result.clone();
    let server = responses::start_mock_server().await;
    let child_turn = responses::mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| responses::body_contains(request, &child_prompt_match),
        responses::sse(vec![
            responses::ev_response_created("resp-queued-degraded-reservation-child"),
            responses::ev_assistant_message("msg-queued-degraded-reservation-child", &child_result),
            responses::ev_completed("resp-queued-degraded-reservation-child"),
        ]),
    )
    .await;
    let root_wake = responses::mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| responses::body_contains(request, &root_result_match),
        responses::sse(vec![
            responses::ev_response_created("resp-queued-degraded-reservation-root"),
            responses::ev_assistant_message(
                "msg-queued-degraded-reservation-root",
                "retained wake received",
            ),
            responses::ev_completed("resp-queued-degraded-reservation-root"),
        ]),
    )
    .await;

    let store_id = uuid::Uuid::now_v7().to_string();
    let store = InMemoryThreadStore::for_id(store_id.clone());
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::MultiAgentV2)
        .with_root_config(&format!(
            r#"experimental_thread_store = {{ type = "in_memory", id = "{store_id}" }}"#
        ))
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::new(
                        /*commentary*/ false,
                        AgentFinalResponseHandling::Wake,
                        /*target_messages*/ true,
                        /*queue_input*/ false,
                    )),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle V1 child");
    };

    // Preserve the pre-admission snapshot, then fail the post-admission task/policy batch.
    // The target input is accepted, but the source must reload rather than fall back to an
    // older response policy after an uncertain canonical publication.
    store
        .fail_observation_barrier_after(/*successful_barriers*/ 1, failure)
        .await;
    let queued: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::QueuedPrompt {
                    target: target_thread_id.clone(),
                    input: vec![UserInput::Text {
                        text: queued_prompt,
                        text_elements: Vec::new(),
                    }],
                    response_handling: Some(AgentResponseHandling::Wake),
                },
            },
        })
        .await?;
    assert!(matches!(
        queued.outcome,
        AgentControlOutcome::Prompted {
            target_thread_id: ref prompted_thread_id,
            input_outcome: AgentInputOutcome::Queued,
            post_admission_warning: None,
            ..
        } if prompted_thread_id == &target_thread_id
    ));

    let started = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let started: TurnStartedNotification = app.read_notification("turn/started").await?;
            if started.thread_id == target_thread_id && started.agent_queue.is_some() {
                return Ok::<_, anyhow::Error>(started);
            }
        }
    })
    .await??;
    assert_eq!(
        started
            .agent_queue
            .expect("queued turn provenance")
            .response_handling,
        None,
        "queue provenance must not advertise an unacknowledged response policy"
    );
    assert_failed_queue_publication_requires_reload(
        &mut app,
        &root.thread.id,
        "target input was already admitted; response observation failed",
    )
    .await?;
    timeout(DEFAULT_READ_TIMEOUT, async {
        while child_turn.requests().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await
    .context("publication failure discarded an already admitted queued input")?;
    wait_for_thread_turn_completed(&mut app, &target_thread_id).await?;
    child_turn.single_request();
    assert!(
        root_wake.requests().is_empty(),
        "a quarantined source must not wake under an older unacknowledged policy"
    );

    InMemoryThreadStore::remove_id(&store_id);
    Ok(())
}

async fn assert_failed_queue_publication_requires_reload(
    app: &mut TestAppServer,
    source_thread_id: &str,
    expected_warning: &str,
) -> Result<()> {
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let warning: WarningNotification = app.read_notification("warning").await?;
            if warning.thread_id.as_deref() == Some(source_thread_id)
                && warning.message.contains(expected_warning)
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    // A queued request can acknowledge queue acceptance before publication fails. Its audit
    // warning can consequently race the worker, so establish the failure through the worker's
    // actual warning and the public admission boundary rather than asserting audit timing.
    let request_id = app
        .send_request(
            "turn/start",
            Some(serde_json::to_value(TurnStartParams {
                thread_id: source_thread_id.to_string(),
                input: vec![UserInput::Text {
                    text: "quarantined history must reject new input".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            })?),
        )
        .await?;
    let error = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;
    assert!(
        error
            .error
            .message
            .contains("thread history must be reloaded before accepting more work"),
        "unexpected admission error: {error:?}"
    );
    Ok(())
}

async fn queued_prompt_waits_for_idle_target(
    multi_agent_v2: bool,
    response_handling: Option<AgentResponseHandling>,
) -> Result<()> {
    const ACTIVE_PROMPT: &str = "keep this agent active";
    const QUEUED_PROMPT: &str = "run only after the active turn";
    let expected_handling = AgentResponseHandling {
        queue_input: true,
        ..response_handling.unwrap_or(AgentResponseHandling::new(
            /*commentary*/ false,
            AgentFinalResponseHandling::Passive,
            /*target_messages*/ false,
            /*queue_input*/ false,
        ))
    };

    let server = responses::start_mock_server().await;
    let active_turn = responses::mount_sse_once_match_with_delay(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ACTIVE_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-queue-active"),
            responses::ev_assistant_message(
                "msg-user-control-queue-active",
                "active turn finished",
            ),
            responses::ev_completed("resp-user-control-queue-active"),
        ]),
        Duration::from_secs(/*secs*/ 2),
    )
    .await;
    let queued_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, QUEUED_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-queue-follow-up"),
            responses::ev_assistant_message(
                "msg-user-control-queue-follow-up",
                "queued turn finished",
            ),
            responses::ev_completed("resp-user-control-queue-follow-up"),
        ]),
    )
    .await;
    let source_reply = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, "queued turn finished"),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-queue-source"),
            responses::ev_assistant_message(
                "msg-user-control-queue-source",
                "queued completion received",
            ),
            responses::ev_completed("resp-user-control-queue-source"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config.write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: Some(vec![UserInput::Text {
                        text: ACTIVE_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }]),
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an active child");
    };
    timeout(DEFAULT_READ_TIMEOUT, async {
        while active_turn.requests().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await
    .context("active child turn did not reach the Responses API")?;

    let queued: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::QueuedPrompt {
                    target: target_thread_id.clone(),
                    input: vec![UserInput::Text {
                        text: QUEUED_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                    response_handling,
                },
            },
        })
        .await?;
    let outcome = agent_control_outcome(queued);
    let AgentControlOutcome::Prompted { submission_id, .. } = &outcome else {
        panic!("queued prompt should return prompted");
    };
    let submission_id = submission_id.clone();
    assert_eq!(
        outcome,
        AgentControlOutcome::Prompted {
            target_thread_id: target_thread_id.clone(),
            submission_id: submission_id.clone(),
            input_outcome: AgentInputOutcome::Queued,
            post_admission_warning: None,
        }
    );
    let pending: AgentQueueListResponse = app
        .request(|request_id| ClientRequest::AgentQueueList {
            request_id,
            params: AgentQueueListParams {
                root_thread_id: root.thread.id.clone(),
                cursor: None,
                limit: None,
            },
        })
        .await?;
    assert_eq!(
        pending,
        AgentQueueListResponse {
            data: vec![AgentQueueEntry {
                id: submission_id.clone(),
                source_thread_id: root.thread.id.clone(),
                target_thread_id: target_thread_id.clone(),
                input: vec![UserInput::Text {
                    text: QUEUED_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                prompt_preview: QUEUED_PROMPT.to_string(),
                response_handling: expected_handling,
                authored_selector: Some(target_thread_id.clone()),
            }],
            next_cursor: None,
        }
    );

    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: TurnCompletedNotification =
                app.read_notification("turn/completed").await?;
            if completed.thread_id == target_thread_id {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;

    assert!(
        !active_turn
            .single_request()
            .body_contains_text(QUEUED_PROMPT)
    );
    timeout(DEFAULT_READ_TIMEOUT, async {
        while queued_turn.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("queued child turn did not reach the Responses API")?;
    assert!(
        queued_turn
            .single_request()
            .body_contains_text(QUEUED_PROMPT)
    );
    let queued_started = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let started: TurnStartedNotification = app.read_notification("turn/started").await?;
            if started.thread_id == target_thread_id && started.agent_queue.is_some() {
                return Ok::<_, anyhow::Error>(started);
            }
        }
    })
    .await??;
    assert_eq!(
        queued_started,
        TurnStartedNotification {
            thread_id: target_thread_id.clone(),
            turn: queued_started.turn.clone(),
            agent_queue: Some(AgentQueueTurnMetadata {
                queue_id: submission_id.clone(),
                source_thread_id: root.thread.id.clone(),
                response_handling: Some(expected_handling),
            }),
        }
    );
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: TurnCompletedNotification =
                app.read_notification("turn/completed").await?;
            if completed.thread_id == target_thread_id {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    let drained: AgentQueueListResponse = app
        .request(|request_id| ClientRequest::AgentQueueList {
            request_id,
            params: AgentQueueListParams {
                root_thread_id: root.thread.id.clone(),
                cursor: None,
                limit: None,
            },
        })
        .await?;
    assert_eq!(
        drained,
        AgentQueueListResponse {
            data: Vec::new(),
            next_cursor: None,
        }
    );

    let history: ThreadReadResponse = app
        .request(|request_id| ClientRequest::ThreadRead {
            request_id,
            params: ThreadReadParams {
                thread_id: root.thread.id.clone(),
                include_turns: true,
            },
        })
        .await?;
    assert_eq!(
        history
            .thread
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .filter(|item| matches!(
                item.payload,
                ThreadItemPayload::UserAgentControl {
                    action: AuditAgentControlAction::QueuedPrompt,
                    ..
                }
            ))
            .count(),
        1,
        "queue admission should create one source audit item"
    );
    if response_handling.is_none() {
        timeout(DEFAULT_READ_TIMEOUT, async {
            while source_reply.requests().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("default queued completion did not reach the source model")?;
        assert!(
            source_reply
                .single_request()
                .body_contains_text("queued turn finished")
        );
    }
    Ok(())
}

#[tokio::test]
async fn agent_queue_delete_removes_pending_input_and_rejects_a_stale_id() -> Result<()> {
    const ACTIVE_PROMPT: &str = "keep the queue target active";
    const QUEUED_PROMPT: &str = "remove this queued task before admission";

    let server = responses::start_mock_server().await;
    let active_turn = responses::mount_sse_once_match_with_delay(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ACTIVE_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-delete-queued-input-active"),
            responses::ev_assistant_message(
                "msg-delete-queued-input-active",
                "active task completed",
            ),
            responses::ev_completed("resp-delete-queued-input-active"),
        ]),
        Duration::from_secs(/*secs*/ 2),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: Some(vec![UserInput::Text {
                        text: ACTIVE_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }]),
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("active queue target should spawn");
    };
    timeout(DEFAULT_READ_TIMEOUT, async {
        while active_turn.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        active_turn
            .single_request()
            .body_contains_text(ACTIVE_PROMPT)
    );

    let queued: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::QueuedPrompt {
                    target: target_thread_id,
                    input: vec![UserInput::Text {
                        text: QUEUED_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Prompted {
        submission_id,
        input_outcome: AgentInputOutcome::Queued,
        ..
    } = agent_control_outcome(queued)
    else {
        panic!("active-target prompt should queue");
    };

    let deleted: AgentQueueDeleteResponse = app
        .request(|request_id| ClientRequest::AgentQueueDelete {
            request_id,
            params: AgentQueueDeleteParams {
                root_thread_id: root.thread.id.clone(),
                id: submission_id.clone(),
            },
        })
        .await?;
    assert_eq!(
        deleted,
        AgentQueueDeleteResponse {
            id: submission_id.clone(),
        }
    );
    let listed: AgentQueueListResponse = app
        .request(|request_id| ClientRequest::AgentQueueList {
            request_id,
            params: AgentQueueListParams {
                root_thread_id: root.thread.id.clone(),
                cursor: None,
                limit: None,
            },
        })
        .await?;
    assert_eq!(
        listed,
        AgentQueueListResponse {
            data: Vec::new(),
            next_cursor: None,
        }
    );

    let stale_delete_id = app
        .send_raw_request(
            "agentQueue/delete",
            Some(serde_json::to_value(AgentQueueDeleteParams {
                root_thread_id: root.thread.id,
                id: submission_id.clone(),
            })?),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(stale_delete_id))
        .await?;
    assert!(
        error
            .error
            .message
            .contains(&format!("agent queue entry not found: {submission_id}")),
        "unexpected stale-delete error: {}",
        error.error.message
    );
    Ok(())
}

#[tokio::test]
async fn user_control_prompt_reopens_closed_target_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        for admission in [
            ClosedTargetPromptAdmission::Direct,
            ClosedTargetPromptAdmission::Queued,
        ] {
            user_control_prompt_reopens_closed_target(multi_agent_v2, admission).await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ClosedTargetPromptAdmission {
    Direct,
    Queued,
}

async fn user_control_prompt_reopens_closed_target(
    multi_agent_v2: bool,
    admission: ClosedTargetPromptAdmission,
) -> Result<()> {
    let (prompt, action, audit_action) = match admission {
        ClosedTargetPromptAdmission::Direct => (
            "continue work after the user reopens this agent",
            AgentControlAction::Prompt {
                target: "2".to_string(),
                input: vec![UserInput::Text {
                    text: "continue work after the user reopens this agent".to_string(),
                    text_elements: Vec::new(),
                }],
                response_handling: Some(AgentResponseHandling::new(
                    /*commentary*/ false,
                    AgentFinalResponseHandling::Presentation,
                    /*target_messages*/ false,
                    /*queue_input*/ false,
                )),
            },
            AuditAgentControlAction::Prompt,
        ),
        ClosedTargetPromptAdmission::Queued => (
            "run queued work after the user reopens this agent",
            AgentControlAction::QueuedPrompt {
                target: "2".to_string(),
                input: vec![UserInput::Text {
                    text: "run queued work after the user reopens this agent".to_string(),
                    text_elements: Vec::new(),
                }],
                response_handling: Some(AgentResponseHandling::Presentation),
            },
            AuditAgentControlAction::QueuedPrompt,
        ),
    };

    let server = responses::start_mock_server().await;
    let resumed_turn = responses::mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| responses::body_contains(request, prompt),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-resumed-prompt"),
            responses::ev_assistant_message(
                "msg-user-control-resumed-prompt",
                "resumed prompt finished",
            ),
            responses::ev_completed("resp-user-control-resumed-prompt"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config.write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle child");
    };

    let closed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::Close {
                    target: "2".to_string(),
                    response_handling: None,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(closed),
        AgentControlOutcome::Closed {
            target_thread_id: target_thread_id.clone(),
        }
    );

    let prompted: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action,
            },
        })
        .await?;
    let AgentControlOutcome::Prompted {
        target_thread_id: prompted_thread_id,
        submission_id,
        input_outcome,
        post_admission_warning,
    } = agent_control_outcome(prompted)
    else {
        panic!("closed target prompt should be admitted");
    };
    assert_eq!(prompted_thread_id, target_thread_id);
    assert_eq!(
        input_outcome,
        match admission {
            ClosedTargetPromptAdmission::Queued => AgentInputOutcome::Queued,
            ClosedTargetPromptAdmission::Direct => AgentInputOutcome::Admitted,
        }
    );
    assert_eq!(post_admission_warning, None);
    if matches!(admission, ClosedTargetPromptAdmission::Queued) {
        let started = timeout(DEFAULT_READ_TIMEOUT, async {
            loop {
                let started: TurnStartedNotification =
                    app.read_notification("turn/started").await?;
                if started.thread_id == target_thread_id {
                    return Ok::<_, anyhow::Error>(started);
                }
            }
        })
        .await??;
        assert_eq!(
            started.agent_queue,
            Some(AgentQueueTurnMetadata {
                queue_id: submission_id,
                source_thread_id: root.thread.id.clone(),
                response_handling: Some(AgentResponseHandling::new(
                    /*commentary*/ false,
                    AgentFinalResponseHandling::Presentation,
                    /*target_messages*/ false,
                    /*queue_input*/ true,
                )),
            })
        );
    }

    let prompt_audit = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                app.read_notification("item/completed").await?;
            if matches!(
                completed.item.payload,
                ThreadItemPayload::UserAgentControl {
                    action,
                    target_thread_id: Some(ref audited_target),
                    ..
                } if action == audit_action && audited_target == &target_thread_id
            ) {
                return Ok::<_, anyhow::Error>(completed.item);
            }
        }
    })
    .await??;
    assert!(matches!(
        prompt_audit.payload,
        ThreadItemPayload::UserAgentControl {
            authored_selector: Some(ref selector),
            prompt_preview: Some(ref prompt_preview),
            resumed_target: true,
            status: UserAgentControlStatus::Succeeded,
            ..
        } if selector == "2" && prompt_preview == prompt
    ));

    resumed_turn.single_request();
    Ok(())
}

#[tokio::test]
async fn max_depth_agent_can_observe_and_resume_existing_same_root_target_in_v1_and_v2()
-> Result<()> {
    for multi_agent_v2 in [false, true] {
        max_depth_agent_can_observe_and_resume_existing_same_root_target(multi_agent_v2).await?;
    }
    Ok(())
}

async fn max_depth_agent_can_observe_and_resume_existing_same_root_target(
    multi_agent_v2: bool,
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config
        .with_root_config("[agents]\nmax_depth = 2")
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;

    let first_child: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: first_child_id,
        ..
    } = agent_control_outcome(first_child)
    else {
        panic!("first child should spawn");
    };
    let second_child: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: first_child_id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: max_depth_child_id,
        ..
    } = agent_control_outcome(second_child)
    else {
        panic!("max-depth child should spawn");
    };
    let beyond_depth: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: max_depth_child_id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: beyond_depth_id,
        ..
    } = agent_control_outcome(beyond_depth)
    else {
        panic!("explicit user spawn should exceed the autonomous model depth budget");
    };
    let beyond_depth_request_id = app
        .send_thread_read_request(ThreadReadParams {
            thread_id: beyond_depth_id.clone(),
            include_turns: false,
        })
        .await?;
    let beyond_depth_read_response: ThreadReadResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_response(beyond_depth_request_id),
    )
    .await??;
    let beyond_depth_thread = beyond_depth_read_response.thread;
    assert!(matches!(
        beyond_depth_thread.source,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth: 3,
            ..
        }) if parent_thread_id.to_string() == max_depth_child_id
    ));
    let _: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: max_depth_child_id.clone(),
                authored_selector: Some(beyond_depth_id.clone()),
                action: AgentControlAction::Close {
                    target: beyond_depth_id,
                    response_handling: None,
                },
            },
        })
        .await?;

    let foreign_root = app.start_thread(ThreadStartParams::default()).await?;
    let foreign_child: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: foreign_root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: foreign_child_id,
        ..
    } = agent_control_outcome(foreign_child)
    else {
        panic!("foreign child should spawn");
    };
    let _: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: foreign_root.thread.id,
                authored_selector: Some(foreign_child_id.clone()),
                action: AgentControlAction::Close {
                    target: foreign_child_id.clone(),
                    response_handling: None,
                },
            },
        })
        .await?;
    let adopted_beyond_depth: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: max_depth_child_id.clone(),
                authored_selector: Some(foreign_child_id.clone()),
                action: AgentControlAction::Resume {
                    task: None,
                    target: foreign_child_id.clone(),
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(adopted_beyond_depth),
        AgentControlOutcome::Resumed {
            target_thread_id: ref adopted_id,
            post_commit_warning: None,
            ..
        } if adopted_id == &foreign_child_id
    ));
    let adopted_beyond_depth_request_id = app
        .send_thread_read_request(ThreadReadParams {
            thread_id: foreign_child_id.clone(),
            include_turns: false,
        })
        .await?;
    let adopted_beyond_depth_read_response: ThreadReadResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_response(adopted_beyond_depth_request_id),
    )
    .await??;
    let adopted_beyond_depth_thread = adopted_beyond_depth_read_response.thread;
    assert!(matches!(
        adopted_beyond_depth_thread.source,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth: 3,
            ..
        }) if parent_thread_id.to_string() == max_depth_child_id
    ));
    let _: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: max_depth_child_id.clone(),
                authored_selector: Some(foreign_child_id.clone()),
                action: AgentControlAction::Close {
                    target: foreign_child_id,
                    response_handling: None,
                },
            },
        })
        .await?;

    let sibling: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: sibling_id,
        ..
    } = agent_control_outcome(sibling)
    else {
        panic!("sibling should spawn");
    };

    let observed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: max_depth_child_id.clone(),
                authored_selector: Some(sibling_id.clone()),
                action: AgentControlAction::Resume {
                    task: None,
                    target: sibling_id.clone(),
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(observed),
        AgentControlOutcome::Resumed {
            target_thread_id: ref observed_id,
            observation_binding: Some(AgentObservationBinding::NextTurn),
            post_commit_warning: None,
            ..
        } if observed_id == &sibling_id
    ));

    let _: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(sibling_id.clone()),
                action: AgentControlAction::Close {
                    target: sibling_id.clone(),
                    response_handling: None,
                },
            },
        })
        .await?;
    let resumed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: max_depth_child_id,
                authored_selector: Some(sibling_id.clone()),
                action: AgentControlAction::Resume {
                    task: None,
                    target: sibling_id.clone(),
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(resumed),
        AgentControlOutcome::Resumed {
            target_thread_id: ref resumed_id,
            observation_binding: Some(AgentObservationBinding::NextTurn),
            post_commit_warning: None,
            ..
        } if resumed_id == &sibling_id
    ));
    Ok(())
}

#[tokio::test]
async fn user_control_adopts_a_stored_standalone_rollout_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        user_control_adopts_a_stored_standalone_rollout(multi_agent_v2).await?;
    }
    Ok(())
}

async fn user_control_adopts_a_stored_standalone_rollout(multi_agent_v2: bool) -> Result<()> {
    const FOREIGN_SEED_PROMPT: &str = "materialize the standalone rollout";
    const ADOPTED_PROMPT: &str = "work after explicit user adoption";

    let server = responses::start_mock_server().await;
    let foreign_seed_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, FOREIGN_SEED_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-adoption-seed"),
            responses::ev_assistant_message(
                "msg-user-control-adoption-seed",
                "standalone rollout ready",
            ),
            responses::ev_completed("resp-user-control-adoption-seed"),
        ]),
    )
    .await;
    let adopted_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ADOPTED_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-adoption-work"),
            responses::ev_assistant_message(
                "msg-user-control-adoption-work",
                "adopted rollout finished",
            ),
            responses::ev_completed("resp-user-control-adoption-work"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config.write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;
    let foreign = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;
    let _: codex_app_server_protocol::TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: foreign.thread.id.clone(),
                input: vec![UserInput::Text {
                    text: FOREIGN_SEED_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: TurnCompletedNotification =
                app.read_notification("turn/completed").await?;
            if completed.thread_id == foreign.thread.id {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    foreign_seed_turn.single_request();

    let _: ThreadArchiveResponse = app
        .request(|request_id| ClientRequest::ThreadArchive {
            request_id,
            params: ThreadArchiveParams {
                thread_id: foreign.thread.id.clone(),
            },
        })
        .await?;

    let resumed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some(foreign.thread.id.clone()),
                action: AgentControlAction::Resume {
                    task: None,
                    target: foreign.thread.id.clone(),
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let adopted_nickname = match agent_control_outcome(resumed) {
        AgentControlOutcome::Resumed {
            target_thread_id,
            agent_ref: Some(ref agent_ref),
            nickname: Some(nickname),
            observation_binding: Some(AgentObservationBinding::NextTurn),
            post_commit_warning: None,
            ..
        } if target_thread_id == foreign.thread.id && agent_ref == "2" => nickname,
        other => panic!("unexpected standalone adoption response: {other:?}"),
    };
    assert!(
        !adopted_nickname.eq_ignore_ascii_case(codex_protocol::MAIN_AGENT_NICKNAME),
        "an adopted foreign root should receive a generated child nickname"
    );
    let adoption_audit = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                app.read_notification("item/completed").await?;
            if matches!(
                completed.item.payload,
                ThreadItemPayload::UserAgentControl {
                    action: AuditAgentControlAction::Resume,
                    ..
                }
            ) {
                return Ok::<_, anyhow::Error>(completed.item);
            }
        }
    })
    .await??;
    assert!(matches!(
        adoption_audit.payload,
        ThreadItemPayload::UserAgentControl {
            action: AuditAgentControlAction::Resume,
            target_thread_id: Some(ref target_thread_id),
            ref previous_owner_session_id,
            new_owner_session_id: Some(ref new_owner_session_id),
            status: UserAgentControlStatus::Succeeded,
            ..
        } if target_thread_id == &foreign.thread.id
            && new_owner_session_id == &root.thread.id
            && previous_owner_session_id
                .as_deref()
                .is_none_or(|prev| prev == foreign.thread.id.as_str())
    ));
    let adopted_thread_request_id = app
        .send_thread_read_request(ThreadReadParams {
            thread_id: foreign.thread.id.clone(),
            include_turns: false,
        })
        .await?;
    let adopted_thread_read_response: ThreadReadResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_response(adopted_thread_request_id),
    )
    .await??;
    let adopted_thread = adopted_thread_read_response.thread;
    assert_eq!(adopted_thread.session_id, root.thread.id);
    assert_eq!(
        adopted_thread.parent_thread_id.as_deref(),
        Some(root.thread.id.as_str())
    );
    assert_eq!(
        adopted_thread.agent_nickname.as_deref(),
        Some(adopted_nickname.as_str())
    );
    assert!(
        matches!(
            adopted_thread.source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        ),
        "adopted standalone rollout must have a live child source"
    );
    let aliases: codex_app_server_protocol::AgentAliasListResponse = app
        .request(|request_id| ClientRequest::AgentAliasList {
            request_id,
            params: codex_app_server_protocol::AgentAliasListParams {
                root_thread_id: root.thread.id.clone(),
                cursor: None,
                limit: None,
            },
        })
        .await?;
    assert_eq!(
        aliases
            .data
            .iter()
            .find(|alias| alias.thread_id == foreign.thread.id)
            .map(|alias| (alias.agent_ref.as_str(), alias.nickname.as_deref())),
        Some(("2", Some(adopted_nickname.as_str())))
    );

    let prompted: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: None,
                action: AgentControlAction::ReservedPrompt {
                    target: foreign.thread.id.clone(),
                    input: vec![UserInput::Text {
                        text: ADOPTED_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(prompted),
        AgentControlOutcome::ReservedPrompted {
            target_thread_id,
            ..
        } if target_thread_id == foreign.thread.id
    ));
    adopted_turn.single_request();
    Ok(())
}

#[tokio::test]
async fn user_control_adoption_records_the_previous_owner_in_v1_and_v2() -> Result<()> {
    for multi_agent_v2 in [false, true] {
        user_control_adoption_records_the_previous_owner(multi_agent_v2).await?;
    }
    Ok(())
}

async fn user_control_adoption_records_the_previous_owner(multi_agent_v2: bool) -> Result<()> {
    const MODEL: &str = "gpt-5.5";
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri());
    let config = if multi_agent_v2 {
        config.enable_feature(Feature::MultiAgentV2)
    } else {
        config.disable_feature(Feature::MultiAgentV2)
    };
    config.write(codex_home.path())?;
    let version = if multi_agent_v2 {
        MultiAgentVersion::V2
    } else {
        MultiAgentVersion::V1
    };
    let mut model = model_info_from_slug(MODEL);
    model.visibility = ModelVisibility::List;
    model.multi_agent_version = Some(version);
    write_models_cache_with_models(codex_home.path(), vec![model]).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let previous_owner = app
        .start_thread(ThreadStartParams {
            model: Some(MODEL.to_string()),
            ..Default::default()
        })
        .await?;
    let new_owner = app
        .start_thread(ThreadStartParams {
            model: Some(MODEL.to_string()),
            ..Default::default()
        })
        .await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: previous_owner.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle child");
    };
    let prompt_request_id = app
        .send_raw_request(
            "agent/control",
            Some(serde_json::to_value(AgentControlParams {
                source_thread_id: new_owner.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::Prompt {
                    target: target_thread_id.clone(),
                    input: vec![UserInput::Text {
                        text: "must not cross the live ownership boundary".to_string(),
                        text_elements: Vec::new(),
                    }],
                    response_handling: None,
                },
            })?),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(prompt_request_id))
        .await?;
    assert!(
        error
            .error
            .message
            .contains("is not controlled by this root"),
        "unexpected foreign-child error: {}",
        error.error.message
    );
    let resume_request_id = app
        .send_raw_request(
            "agent/control",
            Some(serde_json::to_value(AgentControlParams {
                source_thread_id: new_owner.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::Resume {
                    task: None,
                    target: target_thread_id.clone(),
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            })?),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(resume_request_id))
        .await?;
    // Both versions hide a live foreign child from resume. The owning root
    // must close it before the destination can adopt it explicitly by UUID.
    assert_eq!(
        error.error.message,
        format!("agent not found: {target_thread_id}"),
        "unexpected {version:?} live-adoption error",
    );

    let closed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: previous_owner.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::Close {
                    target: target_thread_id.clone(),
                    response_handling: None,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(closed),
        AgentControlOutcome::Closed {
            target_thread_id: target_thread_id.clone(),
        }
    );

    let resumed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: new_owner.thread.id.clone(),
                authored_selector: Some(target_thread_id.clone()),
                action: AgentControlAction::Resume {
                    task: None,
                    target: target_thread_id.clone(),
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(resumed),
        AgentControlOutcome::Resumed {
            target_thread_id: ref resumed_thread_id,
            agent_ref: Some(ref agent_ref),
            nickname: Some(_),
            observation_binding: Some(AgentObservationBinding::NextTurn),
            post_commit_warning: None,
            ..
        } if resumed_thread_id == &target_thread_id && agent_ref == "2"
    ));

    let adoption_audit = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                app.read_notification("item/completed").await?;
            if matches!(
                completed.item.payload,
                ThreadItemPayload::UserAgentControl {
                    action: AuditAgentControlAction::Resume,
                    status: UserAgentControlStatus::Succeeded,
                    target_thread_id: Some(ref audited_target),
                    ..
                } if audited_target == &target_thread_id
            ) {
                return Ok::<_, anyhow::Error>(completed.item);
            }
        }
    })
    .await??;
    assert!(matches!(
        adoption_audit.payload,
        ThreadItemPayload::UserAgentControl {
            previous_owner_session_id: Some(ref previous_owner_session_id),
            new_owner_session_id: Some(ref new_owner_session_id),
            status: UserAgentControlStatus::Succeeded,
            ..
        } if previous_owner_session_id == &previous_owner.thread.id
            && new_owner_session_id == &new_owner.thread.id
    ));
    let adopted_thread_request_id = app
        .send_thread_read_request(ThreadReadParams {
            thread_id: target_thread_id.clone(),
            include_turns: false,
        })
        .await?;
    let adopted_thread_read_response: ThreadReadResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_response(adopted_thread_request_id),
    )
    .await??;
    let adopted_thread = adopted_thread_read_response.thread;
    assert_eq!(adopted_thread.session_id, new_owner.thread.id);
    let aliases_from_adopted_child: codex_app_server_protocol::AgentAliasListResponse = app
        .request(|request_id| ClientRequest::AgentAliasList {
            request_id,
            params: codex_app_server_protocol::AgentAliasListParams {
                root_thread_id: target_thread_id.clone(),
                cursor: None,
                limit: None,
            },
        })
        .await?;
    assert_eq!(
        aliases_from_adopted_child
            .data
            .iter()
            .map(|alias| alias.thread_id.as_str())
            .collect::<Vec<_>>(),
        vec![new_owner.thread.id.as_str(), target_thread_id.as_str()]
    );
    Ok(())
}

#[tokio::test]
async fn passive_close_replay_precedes_the_next_user_prompt() -> Result<()> {
    const CHILD_PROMPT: &str = "complete before passive replay on close";
    const CHILD_RESULT: &str = "completed child response waiting while root is idle";
    const ROOT_PROMPT: &str = "inspect the passively replayed close response";

    let server = responses::start_mock_server().await;
    let child_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, CHILD_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-close-passive-child"),
            responses::ev_assistant_message("msg-close-passive-child", CHILD_RESULT),
            responses::ev_completed("resp-close-passive-child"),
        ]),
    )
    .await;
    let root_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ROOT_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-close-passive-root"),
            responses::ev_assistant_message(
                "msg-close-passive-root",
                "passive close response inspected",
            ),
            responses::ev_completed("resp-close-passive-root"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle child");
    };

    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: target_thread_id.clone(),
        input: vec![UserInput::Text {
            text: CHILD_PROMPT.to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    child_turn.single_request();

    let closed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::Close {
                    target: "2".to_string(),
                    response_handling: Some(AgentResponseHandling::new(
                        /*commentary*/ false,
                        AgentFinalResponseHandling::Passive,
                        /*target_messages*/ false,
                        /*queue_input*/ false,
                    )),
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(closed),
        AgentControlOutcome::Closed {
            target_thread_id: target_thread_id.clone(),
        }
    );

    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: root.thread.id.clone(),
        input: vec![UserInput::Text {
            text: ROOT_PROMPT.to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    let relevant_input_order = root_turn
        .single_request()
        .input()
        .into_iter()
        .filter_map(|item| {
            let contains_text = |expected: &str| {
                item["content"].as_array().is_some_and(|content| {
                    content.iter().any(|part| {
                        part["type"] == "input_text"
                            && part["text"]
                                .as_str()
                                .is_some_and(|text| text.contains(expected))
                    })
                })
            };
            if item["type"] == "agent_message" && contains_text(CHILD_RESULT) {
                Some("child completion")
            } else if item["type"] == "message"
                && item["role"] == "user"
                && contains_text(ROOT_PROMPT)
            {
                Some("user prompt")
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        relevant_input_order,
        vec!["child completion", "user prompt"]
    );
    let root_thread: ThreadReadResponse = app
        .request(|request_id| ClientRequest::ThreadRead {
            request_id,
            params: ThreadReadParams {
                thread_id: root.thread.id,
                include_turns: true,
            },
        })
        .await?;
    let projected_agent_messages = root_thread
        .thread
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(|item| {
            let ThreadItemPayload::AgentMessage { id, text, .. } = &item.payload else {
                return None;
            };
            Some((id.as_str(), text.as_str()))
        })
        .collect::<Vec<_>>();
    let expected_completion =
        format!("Agent final answer from `{target_thread_id}`:\n\n{CHILD_RESULT}");
    assert!(
        projected_agent_messages
            .iter()
            .any(|(id, text)| { id.starts_with("msg_c_") && *text == expected_completion }),
        "passive close replay should project as a visible completion"
    );
    assert!(
        projected_agent_messages
            .iter()
            .all(|(_id, text)| !text.contains("<subagent_notification>")),
        "the internal V1 completion envelope should not render as an ordinary agent message"
    );
    Ok(())
}

#[tokio::test]
async fn close_with_none_does_not_replay_a_completed_response() -> Result<()> {
    const CHILD_PROMPT: &str = "complete without replay on close";
    const CHILD_RESULT: &str = "completed child response that must stay hidden";
    const ROOT_CHECK_PROMPT: &str = "check context after closing the child";

    let server = responses::start_mock_server().await;
    let child_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, CHILD_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-close-none-child"),
            responses::ev_assistant_message("msg-close-none-child", CHILD_RESULT),
            responses::ev_completed("resp-close-none-child"),
        ]),
    )
    .await;
    let root_check_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ROOT_CHECK_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-close-none-root-check"),
            responses::ev_assistant_message(
                "msg-close-none-root-check",
                "close-none context checked",
            ),
            responses::ev_completed("resp-close-none-root-check"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app.start_thread(ThreadStartParams::default()).await?;
    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Presentation),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id, ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn an idle child");
    };

    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: target_thread_id.clone(),
        input: vec![UserInput::Text {
            text: CHILD_PROMPT.to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    child_turn.single_request();

    let closed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::Close {
                    target: "2".to_string(),
                    response_handling: Some(AgentResponseHandling::new(
                        /*commentary*/ false,
                        AgentFinalResponseHandling::None,
                        /*target_messages*/ false,
                        /*queue_input*/ false,
                    )),
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(closed),
        AgentControlOutcome::Closed {
            target_thread_id: target_thread_id.clone(),
        }
    );

    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: root.thread.id,
        input: vec![UserInput::Text {
            text: ROOT_CHECK_PROMPT.to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    assert!(
        !root_check_turn
            .single_request()
            .body_contains_text(CHILD_RESULT),
        "finalResponse none must not replay the completed child response"
    );
    Ok(())
}

#[tokio::test]
async fn user_control_keeps_v2_identity_and_durable_response_observation() -> Result<()> {
    const SPAWN_PROMPT: &str = "user-authored V2 spawn task";
    const FOLLOW_UP_PROMPT: &str = "user-authored V2 follow-up task";
    const ROOT_CHECK_PROMPT: &str = "check the V2 source context";

    let server = responses::start_mock_server().await;
    let spawned_child_turn = responses::mount_sse_once_match_with_delay(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, SPAWN_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-v2"),
            responses::ev_assistant_message("msg-user-control-v2", "V2 child done"),
            responses::ev_completed("resp-user-control-v2"),
        ]),
        Duration::from_secs(/*secs*/ 2),
    )
    .await;
    let root_check_turn = responses::mount_sse_once_match(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, ROOT_CHECK_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-v2-root-check"),
            responses::ev_assistant_message(
                "msg-user-control-v2-root-check",
                "V2 source context checked",
            ),
            responses::ev_completed("resp-user-control-v2-root-check"),
        ]),
    )
    .await;
    let prompted_child_turn = responses::mount_sse_once_match_with_delay(
        &server,
        |request: &wiremock::Request| responses::body_contains(request, FOLLOW_UP_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-user-control-v2-follow-up"),
            responses::ev_assistant_message("msg-user-control-v2-follow-up", "V2 follow-up done"),
            responses::ev_completed("resp-user-control-v2-follow-up"),
        ]),
        Duration::from_secs(/*secs*/ 2),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::MultiAgentV2)
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let root = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;

    let spawned: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: Some(vec![UserInput::Text {
                        text: SPAWN_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }]),
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Wake),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id,
        agent_ref,
        ..
    } = agent_control_outcome(spawned)
    else {
        panic!("user control should spawn a V2 child");
    };
    assert_eq!(agent_ref.as_deref(), Some("2"));

    let observed: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::Observe {
                    target: "2".to_string(),
                    response_handling: AgentObservationMode::Presentation,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(observed),
        AgentControlOutcome::Observed {
            target_thread_id: target_thread_id.clone(),
            previous_response_handling: AgentFinalResponseHandling::Wake,
            response_handling: AgentFinalResponseHandling::Presentation,
            binding: AgentObservationBinding::ActiveTurn,
        }
    );
    let observed_again: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("2".to_string()),
                action: AgentControlAction::Observe {
                    target: "2".to_string(),
                    response_handling: AgentObservationMode::Passive,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(observed_again),
        AgentControlOutcome::Observed {
            target_thread_id: target_thread_id.clone(),
            previous_response_handling: AgentFinalResponseHandling::Presentation,
            response_handling: AgentFinalResponseHandling::Passive,
            binding: AgentObservationBinding::ActiveTurn,
        }
    );
    let spawned_request = spawned_child_turn.single_request();
    assert!(spawned_request.body_contains_text(SPAWN_PROMPT));
    assert!(spawned_request.inputs_of_type("agent_message").is_empty());

    let idle_spawn: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("new".to_string()),
                action: AgentControlAction::Spawn {
                    task: None,
                    role: None,
                    model: None,
                    reasoning_effort: None,
                    input: None,
                    fork_mode: AgentForkMode::None,
                    response_handling: Some(AgentResponseHandling::Wake),
                },
            },
        })
        .await?;
    let AgentControlOutcome::Spawned {
        target_thread_id: idle_thread_id,
        agent_ref: idle_agent_ref,
        ..
    } = agent_control_outcome(idle_spawn)
    else {
        panic!("user control should spawn an idle V2 child");
    };
    assert_eq!(idle_agent_ref.as_deref(), Some("3"));

    let prompted: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: None,
                action: AgentControlAction::ReservedPrompt {
                    target: idle_thread_id.clone(),
                    input: vec![UserInput::Text {
                        text: FOLLOW_UP_PROMPT.to_string(),
                        text_elements: Vec::new(),
                    }],
                },
            },
        })
        .await?;
    assert!(matches!(
        agent_control_outcome(prompted),
        AgentControlOutcome::ReservedPrompted {
            target_thread_id: ref prompted_thread_id,
            ..
        } if prompted_thread_id == &idle_thread_id
    ));
    let observed_first_prompt: AgentControlResponse = app
        .request(|request_id| ClientRequest::AgentControl {
            request_id,
            params: AgentControlParams {
                source_thread_id: root.thread.id.clone(),
                authored_selector: Some("3".to_string()),
                action: AgentControlAction::Observe {
                    target: "3".to_string(),
                    response_handling: AgentObservationMode::Passive,
                },
            },
        })
        .await?;
    assert_eq!(
        agent_control_outcome(observed_first_prompt),
        AgentControlOutcome::Observed {
            target_thread_id: idle_thread_id.clone(),
            previous_response_handling: AgentFinalResponseHandling::Wake,
            response_handling: AgentFinalResponseHandling::Passive,
            binding: AgentObservationBinding::ActiveTurn,
        }
    );
    let prompted_request = prompted_child_turn.single_request();
    assert!(prompted_request.body_contains_text(FOLLOW_UP_PROMPT));
    assert!(prompted_request.inputs_of_type("agent_message").is_empty());

    let child_sources = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let listed: ThreadListResponse = app
                .request(|request_id| ClientRequest::ThreadList {
                    request_id,
                    params: ThreadListParams {
                        current_account_only: false,
                        include_attached_threads: false,
                        attached_to_thread_id: None,
                        included_thread_ids: None,
                        excluded_thread_ids: None,
                        originators: None,
                        cursor: None,
                        limit: Some(10),
                        sort_key: None,
                        sort_direction: None,
                        model_providers: None,
                        originators: None,
                        source_kinds: None,
                        archived: None,
                        section_id: None,
                        project_id: None,
                        cwd: None,
                        use_state_db_only: true,
                        search_term: None,
                        parent_thread_id: Some(root.thread.id.clone()),
                        ancestor_thread_id: None,
                    },
                })
                .await?;
            let children = listed
                .data
                .into_iter()
                .filter(|thread| thread.id == target_thread_id || thread.id == idle_thread_id)
                .map(|thread| thread.source)
                .collect::<Vec<_>>();
            if children.len() == 2 {
                return Ok::<_, anyhow::Error>(children);
            }
            tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await
    .context("user-controlled V2 child is missing from thread/list")??;
    assert!(child_sources.into_iter().all(|source| matches!(
        source,
        SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            agent_path: Some(path),
            ..
        }) if path.as_str().starts_with("/root/user_")
    )));

    let _: codex_app_server_protocol::TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: root.thread.id.clone(),
                input: vec![UserInput::Text {
                    text: ROOT_CHECK_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let root_request = timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            if let Some(request) = root_check_turn
                .requests()
                .into_iter()
                .find(|request| request.body_contains_text(ROOT_CHECK_PROMPT))
            {
                return request;
            }
            tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await
    .context("root context-check request was not captured")?;
    let task_contexts = root_request
        .message_input_texts("user")
        .into_iter()
        .filter(|text| text.contains("<user_agent_task>"))
        .collect::<Vec<_>>();
    assert_eq!(task_contexts.len(), 2);
    assert!(
        task_contexts
            .iter()
            .all(|task| task.contains(r#""agent_path":"/root/user_"#))
    );
    assert!(root_request.body_contains_text(SPAWN_PROMPT));
    assert!(root_request.body_contains_text(FOLLOW_UP_PROMPT));

    Ok(())
}

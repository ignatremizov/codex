use anyhow::Context;
use anyhow::Result;
use codex_core::AgentTreeShutdownFailure;
use codex_core::AgentTreeShutdownFailureReason;
use codex_core::CodexThread;
use codex_core::config::MultiAgentMessageDelivery;
use codex_core::windows_sandbox::WindowsSandboxLevelExt;
use codex_exec_server::CreateDirectoryOptions;
use codex_features::Feature;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::permissions::FileSystemPolicyProjection;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequests;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::submit_thread_settings;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;
use tokio::net::TcpListener;

const FIRST_PROMPT: &str = "spawn the first worker";
const FIRST_TASK: &str = "first worker task";
const SECOND_TASK: &str = "second worker task";
const MULTI_AGENT_V2_NAMESPACE: &str = "collaboration";

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    serde_json::from_slice::<serde_json::Value>(&request.body)
        .is_ok_and(|body| body.to_string().contains(text))
}

fn has_function_call_output(request: &wiremock::Request, call_id: &str) -> bool {
    serde_json::from_slice::<serde_json::Value>(&request.body).is_ok_and(|body| {
        body.get("input")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("type").and_then(serde_json::Value::as_str)
                        == Some("function_call_output")
                        && item.get("call_id").and_then(serde_json::Value::as_str) == Some(call_id)
                })
            })
    })
}

async fn mount_root_collaboration_call(
    server: &wiremock::MockServer,
    prompt: &'static str,
    call_id: &'static str,
    tool_name: &'static str,
    arguments: serde_json::Value,
) -> ResponseMock {
    let response_id = format!("resp-{call_id}");
    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| body_contains(request, prompt),
        sse(vec![
            ev_response_created(&response_id),
            ev_function_call_with_namespace(
                call_id,
                MULTI_AGENT_V2_NAMESPACE,
                tool_name,
                &arguments.to_string(),
            ),
            ev_completed(&response_id),
        ]),
    )
    .await;

    let completion_id = format!("resp-{call_id}-complete");
    let mut answer = ev_assistant_message(&format!("msg-{call_id}"), "collaboration completed");
    answer["item"]["phase"] = json!("final_answer");
    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| has_function_call_output(request, call_id),
        sse(vec![
            ev_response_created(&completion_id),
            answer,
            ev_completed(&completion_id),
        ]),
    )
    .await
}

async fn mount_completed_worker(
    server: &wiremock::MockServer,
    task: &'static str,
    parent_call_id: &'static str,
) -> ResponseMock {
    let response_id = format!("resp-worker-{parent_call_id}");
    let mut answer =
        ev_assistant_message(&format!("msg-worker-{parent_call_id}"), "worker completed");
    answer["item"]["phase"] = json!("final_answer");
    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| {
            body_contains(request, task) && !has_function_call_output(request, parent_call_id)
        },
        sse(vec![
            ev_response_created(&response_id),
            answer,
            ev_completed(&response_id),
        ]),
    )
    .await
}

async fn wait_for_agent_completion(thread: &CodexThread) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            match thread.agent_status().await {
                AgentStatus::Completed(_) => return Ok(()),
                AgentStatus::PendingInit | AgentStatus::Running => {
                    tokio::time::sleep(Duration::from_millis(/*millis*/ 10)).await;
                }
                status => anyhow::bail!("agent reached {status:?} before completing"),
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_nested_spawn_checks_shared_active_execution_capacity() -> Result<()> {
    let server = start_mock_server().await;
    let first_args = serde_json::to_string(&json!({
        "message": FIRST_TASK,
        "task_name": "first",
    }))?;
    mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, FIRST_PROMPT),
        sse(vec![
            ev_response_created("first-response"),
            ev_function_call_with_namespace(
                "first-call",
                MULTI_AGENT_V2_NAMESPACE,
                "spawn_agent",
                &first_args,
            ),
            ev_completed("first-response"),
        ]),
    )
    .await;
    let second_args = serde_json::to_string(&json!({
        "message": SECOND_TASK,
        "task_name": "second",
    }))?;
    mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, FIRST_TASK)
                && body_contains(request, r#"\"agent_name\":\"/root/first\""#)
        },
        sse(vec![
            ev_response_created("first-worker-response"),
            ev_function_call_with_namespace(
                "second-call",
                MULTI_AGENT_V2_NAMESPACE,
                "spawn_agent",
                &second_args,
            ),
            ev_completed("first-worker-response"),
        ]),
    )
    .await;
    let second_followup = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| has_function_call_output(request, "second-call"),
        sse(vec![
            ev_response_created("second-followup-response"),
            ev_assistant_message("second-followup-message", "blocked"),
            ev_completed("second-followup-response"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            has_function_call_output(request, "first-call")
                && body_contains(request, r#"\"agent_name\":\"/root\""#)
        },
        sse(vec![
            ev_response_created("first-followup-response"),
            ev_assistant_message("first-followup-message", "spawned"),
            ev_completed("first-followup-response"),
        ]),
    )
    .await;

    let mut builder = test_codex()
        .with_model("gpt-5.6-sol")
        .with_config(|config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("test config should allow feature update");
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("test config should allow feature update");
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
            config.multi_agent_v2.message_delivery = MultiAgentMessageDelivery::Encrypted;
        });
    let test = builder.build(&server).await?;
    test.submit_turn(FIRST_PROMPT).await?;

    let second_output = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(output) = second_followup.function_call_output_text("second-call") {
                return output;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(
        second_output,
        "collab spawn failed: agent thread limit reached"
    );
    assert_eq!(test.thread_manager.list_thread_ids().await.len(), 2);

    Ok(())
}

#[tokio::test]
#[tracing_test::traced_test]
async fn child_turn_start_preserves_root_attribution() -> Result<()> {
    let server = start_mock_server().await;
    mount_root_collaboration_call(
        &server,
        FIRST_PROMPT,
        "first-call",
        "spawn_agent",
        json!({
            "message": FIRST_TASK,
            "task_message": FIRST_TASK,
            "task_name": "first",
            "fork_turns": "none",
        }),
    )
    .await;
    let worker = mount_completed_worker(&server, FIRST_TASK, "first-call").await;
    let test = test_codex()
        .with_model("gpt-5.6-sol")
        .with_config(|config| {
            config.otel.log_agent_responses = true;
            config.otel.exporter = codex_config::types::OtelExporterKind::OtlpGrpc {
                endpoint: "http://127.0.0.1:1".into(),
                headers: Default::default(),
                tls: None,
            };
            config.features.enable(Feature::Collab).unwrap();
            config.features.enable(Feature::MultiAgentV2).unwrap();
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn(FIRST_PROMPT).await?;
    let thread_ids = test.thread_manager.list_thread_ids().await;
    assert_eq!(thread_ids.len(), 2);
    let mut starts = Vec::new();
    for thread_id in thread_ids {
        let thread = test.thread_manager.get_thread(thread_id).await?;
        if thread_id != test.session_configured.thread_id {
            wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
        }
        thread.flush_rollout().await?;
        let history = test
            .thread_store
            .load_latest_model_context(codex_thread_store::LoadThreadHistoryParams {
                thread_id,
                include_archived: false,
            })
            .await?;
        let execution_turn_ids: Vec<_> = history
            .items
            .iter()
            .filter_map(|item| match item {
                codex_history::RolloutItem::TurnContext(context) => context.turn_id.as_deref(),
                _ => None,
            })
            .collect();
        for item in &history.items {
            if let codex_history::RolloutItem::EventMsg {
                event: EventMsg::TurnStarted(event),
                ..
            } = item
            {
                if execution_turn_ids.contains(&event.turn_id.as_str()) {
                    starts.push((thread_id, event.clone()));
                } else {
                    // An idle parent can persist a completion-only presentation turn.
                    assert_eq!(thread_id, test.session_configured.thread_id);
                    assert_eq!(event.root_turn_id, None);
                    assert!(
                        history.items.iter().any(|item| matches!(
                            item,
                            codex_history::RolloutItem::EventMsg { event: EventMsg::ItemCompleted(completed), .. }
                                if completed.turn_id == event.turn_id
                                    && completed.item.is_sub_agent_completion_presentation()
                        )),
                        "a non-execution turn must contain the child's completion presentation"
                    );
                }
            }
        }
    }
    worker.single_request();
    assert_eq!(starts.len(), 2);
    assert_ne!(starts[0].1.turn_id, starts[1].1.turn_id);
    let root_turn_id = &starts
        .iter()
        .find(|(id, _)| *id == test.session_configured.thread_id)
        .expect("root turn")
        .1
        .turn_id;
    assert!(
        starts
            .iter()
            .all(|(_, event)| { event.root_turn_id.as_ref() == Some(root_turn_id) })
    );
    logs_assert(|lines: &[&str]| {
        let logs: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("codex.agent_response"))
            .collect();
        assert_eq!(logs.len(), 2);
        for (id, turn) in &starts {
            let line = logs
                .iter()
                .find(|line| line.contains(&format!(" conversation.id={id}")))
                .expect("response log");
            let (agent, item, text) = if *id == test.session_configured.thread_id {
                ("main", "msg-first-call", "collaboration completed")
            } else {
                assert!(line.contains(&format!(
                    " parent.conversation.id=\"{}\"",
                    test.session_configured.thread_id
                )));
                assert!(line.contains(&format!(" parent.turn.id={root_turn_id:?}")));
                assert!(line.contains(" initiating.agent.path=\"/root\""));
                ("subagent", "msg-worker-first-call", "worker completed")
            };
            for field in [
                format!(" agent.type={agent:?}"),
                format!(" turn.id={:?}", turn.turn_id),
                format!(" root.turn.id={root_turn_id:?}"),
                format!(" item.id={item:?}"),
                format!(" response={text:?}"),
            ] {
                assert!(line.contains(&field), "missing {field}: {line}");
            }
        }
        Ok(())
    });
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResidencyReload {
    Sender,
    SenderChangesWorkspace,
    SenderPendingConfiguration,
    OwnerChangesWorkspace,
    OwnerNarrowsPermissions,
    OwnerPreservesStricterChild,
    OwnerRevokesWorkspaceRoot,
    OwnerPendingConfiguration,
}

#[test_case(ResidencyReload::Sender, MultiAgentMessageDelivery::Encrypted; "sender preserves stricter child")]
#[test_case(ResidencyReload::SenderChangesWorkspace, MultiAgentMessageDelivery::Encrypted; "sender retains child workspace")]
#[test_case(ResidencyReload::SenderPendingConfiguration, MultiAgentMessageDelivery::Encrypted; "sender follows pending owner configuration")]
#[test_case(ResidencyReload::OwnerChangesWorkspace, MultiAgentMessageDelivery::Encrypted; "owner retains child workspace")]
#[test_case(ResidencyReload::OwnerNarrowsPermissions, MultiAgentMessageDelivery::Encrypted; "owner narrows cached permissions")]
#[test_case(ResidencyReload::OwnerPreservesStricterChild, MultiAgentMessageDelivery::Encrypted; "owner preserves stricter child")]
#[test_case(ResidencyReload::OwnerRevokesWorkspaceRoot, MultiAgentMessageDelivery::Encrypted; "owner revokes cached workspace root")]
#[test_case(ResidencyReload::OwnerPendingConfiguration, MultiAgentMessageDelivery::Encrypted; "owner pending configuration blocks cached authority")]
#[test_case(ResidencyReload::Sender, MultiAgentMessageDelivery::EncryptedWithAudit; "audited queue stays unloaded")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_residency_reload_preserves_inherited_environment_and_tools(
    reload: ResidencyReload,
    message_delivery: MultiAgentMessageDelivery,
) -> Result<()> {
    const EVICT_PROMPT: &str = "spawn the replacement worker";
    const FOLLOWUP_PROMPT: &str = "continue the original worker";
    const FOLLOWUP_TASK: &str = "continue work in the original environment";
    const QUEUE_PROMPT: &str = "queue context without reloading the worker";
    const QUEUED_MESSAGE: &str = "opaque queued worker context";
    const QUEUED_AUDIT: &str = "Readable queued assignment without waking the worker.";

    let server = start_mock_server().await;
    let task_args = |mut args: serde_json::Value| {
        if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
            args["task_message"] = args["message"].clone();
        }
        args
    };
    let first_admission = mount_root_collaboration_call(
        &server,
        FIRST_PROMPT,
        "first-call",
        "spawn_agent",
        task_args(json!({ "message": FIRST_TASK, "task_name": "first", "fork_turns": "none" })),
    )
    .await;
    mount_completed_worker(&server, FIRST_TASK, "first-call").await;

    let replacement_admission = mount_root_collaboration_call(
        &server,
        EVICT_PROMPT,
        "replacement-call",
        "spawn_agent",
        task_args(
            json!({ "message": SECOND_TASK, "task_name": "replacement", "fork_turns": "none" }),
        ),
    )
    .await;
    mount_completed_worker(&server, SECOND_TASK, "replacement-call").await;

    let followup_admission = mount_root_collaboration_call(
        &server,
        FOLLOWUP_PROMPT,
        "followup-call",
        "followup_task",
        task_args(json!({ "target": "first", "message": FOLLOWUP_TASK })),
    )
    .await;
    let reloaded_worker_request =
        mount_completed_worker(&server, FOLLOWUP_TASK, "followup-call").await;
    let mut queue_args = json!({ "target": "first", "message": QUEUED_MESSAGE });
    if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        queue_args["task_message"] = json!(QUEUED_AUDIT);
    }
    let queued = mount_root_collaboration_call(
        &server,
        QUEUE_PROMPT,
        "queue-unloaded",
        "send_message",
        queue_args,
    )
    .await;
    let listed = mount_root_collaboration_call(
        &server,
        "inspect the queued assignment",
        "list-unloaded",
        "list_agents",
        json!({}),
    )
    .await;

    let mut builder = test_codex()
        .with_model("gpt-5.6-sol")
        .with_exec_server_url("none")
        .with_config(move |config| {
            for feature in [
                Feature::Collab,
                Feature::MultiAgentV2,
                Feature::SubagentThreadEnvironments,
            ] {
                config
                    .features
                    .enable(feature)
                    .expect("test config should allow feature update");
            }
            if reload == ResidencyReload::OwnerChangesWorkspace {
                config
                    .features
                    .enable(Feature::DeferredExecutor)
                    .expect("enable deferred executor");
            }
            config.multi_agent_v2.message_delivery = message_delivery;
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
            config
                .permissions
                .set_permission_profile(PermissionProfile::workspace_write())
                .expect("thread permissions should allow workspace writes");
        });
    let test = builder.build_with_remote_and_local_env(&server).await?;
    let mut child_environment = test.executor_environment().selection().clone();
    let (child_permissions, parent_permissions) = match reload {
        ResidencyReload::Sender
        | ResidencyReload::SenderChangesWorkspace
        | ResidencyReload::OwnerChangesWorkspace => (
            PermissionProfile::read_only(),
            PermissionProfile::workspace_write(),
        ),
        ResidencyReload::SenderPendingConfiguration => (
            PermissionProfile::read_only(),
            PermissionProfile::read_only(),
        ),
        ResidencyReload::OwnerNarrowsPermissions => {
            (PermissionProfile::Disabled, PermissionProfile::read_only())
        }
        ResidencyReload::OwnerPreservesStricterChild => {
            (PermissionProfile::read_only(), PermissionProfile::Disabled)
        }
        ResidencyReload::OwnerRevokesWorkspaceRoot | ResidencyReload::OwnerPendingConfiguration => {
            (
                PermissionProfile::workspace_write(),
                PermissionProfile::workspace_write(),
            )
        }
    };
    if reload == ResidencyReload::OwnerRevokesWorkspaceRoot {
        child_environment.cwd = test.workspace_path_uri("retained")?;
        child_environment.workspace_roots = vec![
            child_environment.cwd.clone(),
            test.workspace_path_uri("revoked")?,
        ];
        for root in &child_environment.workspace_roots {
            test.fs()
                .create_directory(
                    root,
                    CreateDirectoryOptions {
                        recursive: true,
                        follow_symlinks: true,
                    },
                    /*sandbox*/ None,
                )
                .await?;
        }
    } else {
        let mut owner_workspace_roots = child_environment.workspace_roots.clone();
        let owner_workspace_root = test.workspace_path_uri("owner-only-root")?;
        test.fs()
            .create_directory(
                &owner_workspace_root,
                CreateDirectoryOptions {
                    recursive: true,
                    follow_symlinks: true,
                },
                /*sandbox*/ None,
            )
            .await?;
        owner_workspace_roots.push(owner_workspace_root);
        child_environment.config = EnvironmentConfigState::Ready(EnvironmentConfig {
            environment_hooks: Default::default(),
            allow_login_shell: test.config.permissions.allow_login_shell,
            workspace_roots: owner_workspace_roots,
            permission_profile: PermissionProfileSnapshot::legacy(child_permissions),
            shell_environment_policy: Default::default(),
            windows_sandbox_level: WindowsSandboxLevel::from_config(&test.config),
            windows_sandbox_type: test.config.permissions.windows_sandbox_type,
            use_legacy_landlock: test.config.features.use_legacy_landlock(),
            exec_policy: None,
            plugins: Default::default(),
            mcp_policy: None,
            network_policy: None,
            selected_capability_roots: Vec::new(),
        });
    }
    if let Some(exec_server_url) = test.executor_environment().exec_server_url() {
        test.thread_manager
            .environment_manager()
            .upsert_environment(
                child_environment.environment_id.clone(),
                exec_server_url.to_string(),
                /*connect_timeout*/ None,
            )?;
    }
    let deferred_executor = if reload == ResidencyReload::OwnerChangesWorkspace {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        child_environment.environment_id = "deferred-child".to_string();
        test.thread_manager
            .environment_manager()
            .upsert_environment(
                child_environment.environment_id.clone(),
                format!("ws://{}", listener.local_addr()?),
                /*connect_timeout*/ None,
            )?;
        let (attach, connection) = tokio::sync::oneshot::channel();
        let (shutdown, stop) = tokio::sync::oneshot::channel();
        let executor = tokio::spawn(super::remote_env::serve_environment_with_agents_md(
            listener, "", connection, stop,
        ));
        Some((attach, shutdown, executor))
    } else {
        None
    };
    let pending_owner = reload == ResidencyReload::SenderPendingConfiguration;
    let mut initial_environment = child_environment.clone();
    if pending_owner {
        initial_environment.config = EnvironmentConfigState::Pending;
    }
    let mut created_threads = test.thread_manager.subscribe_thread_created();

    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            environments: Some(TurnEnvironmentRequests::new(
                test.config.cwd.clone(),
                vec![initial_environment.clone().into_request()],
            )),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn(FIRST_PROMPT).await?;
    let first_output = first_admission
        .function_call_output_text("first-call")
        .context("initial spawn should return an admission result")?;
    let first_result: serde_json::Value = serde_json::from_str(&first_output)
        .with_context(|| format!("initial spawn was rejected: {first_output}"))?;
    assert_eq!(first_result["task_name"], json!("/root/first"));
    let first_thread_id =
        tokio::time::timeout(Duration::from_secs(/*secs*/ 10), created_threads.recv()).await??;
    let first_thread = test.thread_manager.get_thread(first_thread_id).await?;
    wait_for_agent_completion(first_thread.as_ref()).await?;
    assert_eq!(
        first_thread.agent_status().await,
        AgentStatus::Completed(Some("worker completed".to_string())),
    );

    let evicted_thread = Arc::downgrade(&first_thread);
    drop(first_thread);

    let mut parent_environment = child_environment.clone();
    if matches!(
        reload,
        ResidencyReload::SenderChangesWorkspace | ResidencyReload::OwnerChangesWorkspace
    ) {
        parent_environment.cwd = test.workspace_path_uri("owner-only-root")?;
    }
    if reload == ResidencyReload::OwnerRevokesWorkspaceRoot {
        parent_environment.workspace_roots.truncate(1);
    } else if reload == ResidencyReload::OwnerPendingConfiguration {
        parent_environment.config = EnvironmentConfigState::Pending;
    } else {
        let EnvironmentConfigState::Ready(parent_config) = &mut parent_environment.config else {
            unreachable!("child environment config should be ready");
        };
        parent_config.permission_profile = PermissionProfileSnapshot::legacy(parent_permissions);
    }
    let sender_reload = matches!(
        reload,
        ResidencyReload::Sender | ResidencyReload::SenderChangesWorkspace
    ) || pending_owner;
    if sender_reload && !pending_owner {
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                environments: Some(TurnEnvironmentRequests::new(
                    test.config.cwd.clone(),
                    vec![parent_environment.clone().into_request()],
                )),
                ..Default::default()
            },
        )
        .await?;
    }
    test.submit_text_turn(EVICT_PROMPT).await?;
    let replacement_output = replacement_admission
        .function_call_output_text("replacement-call")
        .context("replacement spawn should return an admission result")?;
    let replacement_result: serde_json::Value = serde_json::from_str(&replacement_output)
        .with_context(|| format!("replacement spawn was rejected: {replacement_output}"))?;
    assert_eq!(replacement_result["task_name"], json!("/root/replacement"));
    let replacement_thread_id =
        tokio::time::timeout(Duration::from_secs(/*secs*/ 10), created_threads.recv()).await??;
    let replacement_thread = test
        .thread_manager
        .get_thread(replacement_thread_id)
        .await?;
    wait_for_agent_completion(replacement_thread.as_ref()).await?;
    assert!(
        test.thread_manager
            .get_thread(first_thread_id)
            .await
            .is_err()
    );
    test.submit_text_turn(QUEUE_PROMPT).await?;
    assert_eq!(
        queued.function_call_output_text("queue-unloaded"),
        Some(String::new())
    );
    assert!(
        test.thread_manager
            .get_thread(first_thread_id)
            .await
            .is_err(),
        "queue-only acceptance must preserve local eviction"
    );
    assert_eq!(
        created_threads.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    );
    test.submit_text_turn("inspect the queued assignment")
        .await?;
    let roster: serde_json::Value = serde_json::from_str(
        &listed
            .function_call_output_text("list-unloaded")
            .context("list_agents must return the accepted assignment")?,
    )?;
    let first = roster["agents"]
        .as_array()
        .and_then(|agents| {
            agents
                .iter()
                .find(|agent| agent["agent_name"] == "/root/first")
        })
        .context("evicted worker must remain listed")?;
    assert_eq!(first["agent_status"], json!("completed"));
    assert_eq!(
        first["last_task_message"],
        if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
            json!(QUEUED_AUDIT)
        } else {
            serde_json::Value::Null
        }
    );

    assert!(
        evicted_thread.upgrade().is_none(),
        "evicted child must be dropped"
    );

    // Complete startup only after eviction has captured the child as Starting.
    let deferred_executor = deferred_executor.map(|(attach, shutdown, executor)| {
        attach.send(()).expect("release executor startup");
        (shutdown, executor)
    });
    if !sender_reload {
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                environments: Some(TurnEnvironmentRequests::new(
                    test.config.cwd.clone(),
                    vec![parent_environment.clone().into_request()],
                )),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            test.codex.config_snapshot().await.environments.environments,
            vec![parent_environment]
        );
        // Resume is nonblocking: retry while the released executor finishes startup.
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let result = test
                    .thread_manager
                    .ensure_multi_agent_v2_child_loaded(first_thread_id)
                    .await;
                if reload != ResidencyReload::OwnerChangesWorkspace
                    || !result.as_ref().is_err_and(|err| {
                        err.to_string()
                            .contains("has no matching ready environment binding")
                            || err
                                .to_string()
                                .contains("no longer matches a ready parent environment")
                    })
                {
                    break result;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("child should resume after deferred startup completes")?;
        let expected_error = match reload {
            ResidencyReload::OwnerRevokesWorkspaceRoot
            | ResidencyReload::OwnerPendingConfiguration => {
                Some("no longer matches a ready parent environment")
            }
            ResidencyReload::OwnerNarrowsPermissions
            | ResidencyReload::OwnerPreservesStricterChild
                if test.executor_environment().environment().is_remote() =>
            {
                Some("permissions changed on a remote executor")
            }
            ResidencyReload::Sender
            | ResidencyReload::SenderChangesWorkspace
            | ResidencyReload::SenderPendingConfiguration
            | ResidencyReload::OwnerChangesWorkspace
            | ResidencyReload::OwnerNarrowsPermissions
            | ResidencyReload::OwnerPreservesStricterChild => None,
        };
        if let Some(expected_error) = expected_error {
            let error = result.expect_err("reload must reject stale owner authority");
            assert!(
                error.to_string().contains(expected_error),
                "unexpected reload error: {error}"
            );
            assert!(
                test.thread_manager
                    .get_thread(first_thread_id)
                    .await
                    .is_err()
            );
            return Ok(());
        }
        result?;
        let EnvironmentConfigState::Ready(child_config) = &mut child_environment.config else {
            unreachable!("successfully reloaded child environment config should be ready");
        };
        child_config.permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
    }

    test.submit_text_turn(FOLLOWUP_PROMPT).await?;
    assert_eq!(
        followup_admission.function_call_output_text("followup-call"),
        Some(String::new()),
        "the sender must be able to wake the evicted worker",
    );
    let reloaded_worker = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(thread) = test.thread_manager.get_thread(first_thread_id).await {
                break thread;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the worker should be loaded after successful followup admission")?;
    if pending_owner {
        assert_eq!(
            reloaded_worker.environment_selections().await,
            vec![initial_environment.clone()]
        );
        let EnvironmentConfigState::Ready(config) = &child_environment.config else {
            unreachable!("expected resolved owner configuration");
        };
        test.codex
            .environment_ready(&initial_environment, config.clone())
            .await?;
        let selections = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let selections = reloaded_worker.environment_selections().await;
                if selections
                    .iter()
                    .all(|selection| selection.config != EnvironmentConfigState::Pending)
                {
                    break selections;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("reloaded child should receive the original owner's configuration result")?;
        assert_eq!(selections, vec![child_environment]);
        return Ok(());
    }
    wait_for_agent_completion(reloaded_worker.as_ref()).await?;
    let snapshot = reloaded_worker.config_snapshot().await;
    let mut environments = snapshot.environments.environments;
    let read_only = PermissionProfile::read_only();
    if reload == ResidencyReload::Sender && !test.executor_environment().environment().is_remote() {
        let [actual] = environments.as_mut_slice() else {
            anyhow::bail!("the worker should restore exactly one environment");
        };
        let (EnvironmentConfigState::Ready(actual_config), EnvironmentConfigState::Ready(expected)) =
            (&mut actual.config, &child_environment.config)
        else {
            anyhow::bail!("the restored worker environment must be ready");
        };
        let cwd = child_environment.cwd.to_abs_path()?;
        let enforce = |profile: &PermissionProfile| -> anyhow::Result<_> {
            Ok((
                profile
                    .file_system_sandbox_policy()
                    .resolve_for_enforcement(cwd.as_path(), FileSystemPolicyProjection::Native)?,
                profile.network_sandbox_policy(),
            ))
        };
        // Bounding local permissions can emit redundant metadata read boundaries.
        // Compare the entire enforced filesystem policy, network mode, and profile provenance.
        assert_eq!(
            (
                enforce(actual_config.permission_profile.permission_profile())?,
                actual_config.permission_profile.active_permission_profile(),
                actual_config.permission_profile.profile_workspace_roots(),
            ),
            (
                enforce(expected.permission_profile.permission_profile())?,
                expected.permission_profile.active_permission_profile(),
                expected.permission_profile.profile_workspace_roots(),
            ),
        );
        assert_eq!(enforce(&snapshot.permission_profile)?, enforce(&read_only)?);
        actual_config.permission_profile = expected.permission_profile.clone();
    } else {
        assert_eq!(snapshot.permission_profile, read_only);
    }
    assert_eq!(environments, vec![child_environment]);

    let worker_tools = |response_mock: &ResponseMock| {
        response_mock
            .requests()
            .into_iter()
            .find_map(|request| {
                let body = request.body_json();
                if body["client_metadata"]["thread_id"] != json!(first_thread_id) {
                    return None;
                }
                body.get("tools")
                    .or_else(|| {
                        body["input"]
                            .as_array()?
                            .iter()
                            .find(|item| item["type"] == "additional_tools")?
                            .get("tools")
                    })
                    .cloned()
            })
            .expect("expected a model request for the original worker")
    };
    let reloaded_tools = worker_tools(&reloaded_worker_request);
    assert!(reloaded_tools.to_string().contains("### `exec_command`"));
    if let Some((shutdown, executor)) = deferred_executor {
        shutdown.send(()).expect("stop executor fixture");
        executor.await?;
    }
    let resumed = reloaded_worker_request
        .requests()
        .into_iter()
        .find(|request| request.header("thread-id") == Some(first_thread_id.to_string()))
        .context("follow-up must reach the original worker")?;
    assert!(resumed.body_contains_text(QUEUED_MESSAGE));
    assert!(!resumed.body_contains_text(QUEUED_AUDIT));

    Ok(())
}

#[path = "agent_eviction_tests.rs"]
mod eviction_tests;

#[path = "agent_permission_reload_tests.rs"]
mod permission_reload_tests;

/// Tree shutdown waits for all admitted members, even after registry removal, without crossing
/// into another root's tree.
#[tokio::test]
async fn tree_shutdown_waits_for_children_without_affecting_other_roots() -> Result<()> {
    use codex_core::StartThreadOptions;
    use codex_protocol::error::CodexErrorDetails;
    use codex_protocol::protocol::InternalSessionSource;
    use codex_protocol::protocol::SessionSource;

    let server = start_mock_server().await;
    let admission = mount_root_collaboration_call(
        &server,
        FIRST_PROMPT,
        "first-call",
        "spawn_agent",
        json!({
            "message": FIRST_TASK,
            "task_message": FIRST_TASK,
            "task_name": "first",
            "fork_turns": "none",
        }),
    )
    .await;
    mount_completed_worker(&server, FIRST_TASK, "first-call").await;
    let test = test_codex()
        .with_model("gpt-5.6-sol")
        .with_config(|config| {
            config.features.enable(Feature::Collab).unwrap();
            config.features.enable(Feature::MultiAgentV2).unwrap();
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn(FIRST_PROMPT).await?;
    let output = admission
        .function_call_output_text("first-call")
        .context("spawn should return an admission result")?;
    let result: serde_json::Value =
        serde_json::from_str(&output).with_context(|| format!("spawn was rejected: {output}"))?;
    assert_eq!(result["task_name"], json!("/root/first"));
    let root_id = test.session_configured.thread_id;
    let worker_id = test
        .thread_manager
        .list_thread_ids()
        .await
        .into_iter()
        .find(|id| *id != root_id)
        .expect("spawned worker");
    let worker = test.thread_manager.get_thread(worker_id).await?;
    wait_for_event(&worker, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let internal = test
        .thread_manager
        .spawn_internal_session(
            root_id,
            StartThreadOptions {
                session_source: Some(SessionSource::Internal(InternalSessionSource::Guardian)),
                ..StartThreadOptions::new(test.config.clone())
            },
        )
        .await?;
    let other = test
        .thread_manager
        .start_thread(StartThreadOptions::new(test.config.clone()))
        .await?;

    assert!(test.codex.wait_until_terminated().now_or_never().is_none());
    let shutdown = test
        .thread_manager
        .request_agent_tree_shutdown(worker_id)
        .await?;
    // A live child can leave the registry before its owner finishes teardown.
    test.thread_manager.remove_thread(&worker_id).await;
    let error = match test
        .thread_manager
        .spawn_internal_session(
            root_id,
            StartThreadOptions {
                session_source: Some(SessionSource::Internal(InternalSessionSource::Guardian)),
                ..StartThreadOptions::new(test.config.clone())
            },
        )
        .await
    {
        Ok(_) => panic!("agent-tree shutdown should reject a new internal session"),
        Err(error) => error,
    };
    assert!(matches!(
        error.details(),
        CodexErrorDetails::InvalidRequest(_)
    ));
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), shutdown.wait_detailed())
        .await?
        .expect("tree shutdown should succeed");
    // Legacy waiters observe the same successful completion after a detailed wait.
    shutdown.wait().await?;
    assert!(test.codex.wait_until_terminated().now_or_never().is_some());
    assert!(worker.wait_until_terminated().now_or_never().is_some());
    assert!(
        internal
            .thread
            .wait_until_terminated()
            .now_or_never()
            .is_some()
    );
    assert!(
        other
            .thread
            .wait_until_terminated()
            .now_or_never()
            .is_none()
    );
    // A root that has never used collaboration can also receive the signal.
    let other_shutdown = test
        .thread_manager
        .request_agent_tree_shutdown(other.thread_id)
        .await?;
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), other_shutdown.wait()).await??;
    assert!(
        other
            .thread
            .wait_until_terminated()
            .now_or_never()
            .is_some()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tree_shutdown_cancels_admitted_session_startup() -> Result<()> {
    use codex_core::StartThreadOptions;
    use codex_protocol::error::CodexErrorDetails;
    use codex_protocol::protocol::InternalSessionSource;
    use codex_protocol::protocol::SessionSource;

    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mcp_server = start_mock_server().await;
    let (http_server, control) = AppsTestServer::mount_with_startup_control(&mcp_server).await?;
    let release = control.hold_next_successful_initialize();
    let mut config = test.config.clone();
    let mut servers = config.mcp_servers.get().clone();
    servers.insert(
        "stalled".to_owned(),
        serde_json::from_value(json!({
            "url": format!("{}/api/codex/ps/mcp", http_server.chatgpt_base_url),
            "http_headers": { "Authorization": "Bearer synthetic-test-token" },
            "required": true,
            "startup_timeout_sec": 120,
        }))?,
    );
    config.mcp_servers.set(servers)?;
    let mut start = Box::pin(test.thread_manager.spawn_internal_session(
        root_id,
        StartThreadOptions {
            session_source: Some(SessionSource::Internal(InternalSessionSource::Guardian)),
            ..StartThreadOptions::new(config)
        },
    ));

    tokio::select! {
        _ = &mut start => panic!("startup must wait for the required MCP server"),
        result = tokio::time::timeout(Duration::from_secs(10), async {
            while control.initialize_attempts() == 0 {
                tokio::task::yield_now().await;
            }
        }) => result.context("required MCP initialization did not begin")?,
    }
    let shutdown = test
        .thread_manager
        .request_agent_tree_shutdown(root_id)
        .await?;
    let (start_result, shutdown_result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(&mut start, shutdown.wait())
    })
    .await
    .context("tree shutdown must cancel admitted startup")?;
    shutdown_result?;
    let error = match start_result {
        Ok(_) => panic!("cancelled internal session startup must not succeed"),
        Err(error) => error,
    };
    assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
    drop(release);
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test]
async fn tree_shutdown_reports_persistence_writer_failure() -> Result<()> {
    let server = start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let root_id = test.session_configured.thread_id;

    // Close the real local writer first so Core's shutdown observes a writer failure.
    test.thread_store.shutdown_thread(root_id).await?;
    let shutdown = test
        .thread_manager
        .request_agent_tree_shutdown(root_id)
        .await?;
    let report = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), shutdown.wait_detailed())
        .await?
        .expect_err("shutdown should report the failed persistence writer");

    assert_eq!(
        report.failures,
        vec![AgentTreeShutdownFailure {
            operation: "session_shutdown",
            thread_id: Some(root_id),
            reason: AgentTreeShutdownFailureReason::OperationFailed {
                phase: "close_persistence",
                error_kind: "thread_store_not_found",
            },
        }]
    );
    assert_eq!(report.omitted_failures, 0);
    assert_eq!(
        shutdown
            .wait_detailed()
            .await
            .expect_err("failure persists"),
        report
    );
    shutdown
        .wait()
        .await
        .expect_err("legacy wait must still report the failure");
    Ok(())
}

#[path = "agent_mailbox.rs"]
mod agent_mailbox;

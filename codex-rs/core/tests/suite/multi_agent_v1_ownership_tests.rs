//! V1 tool ownership across live threads and saved rollouts.

use anyhow::Context;
use anyhow::Result;
use codex_core::UserAgentResponseHandling;
use codex_core::UserAgentSpawnOptions;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::ReadThreadByRolloutPathParams;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_completed;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use wiremock::matchers::header;

#[tokio::test]
async fn v1_session_ownership() -> Result<()> {
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.ephemeral = true;
            config.agent_max_threads = Some(1);
        })
        .build_with_auto_env(&server)
        .await?;
    let manager = &test.thread_manager;
    let call = async |tool: &str, args: Value| -> Result<String> {
        let id = ThreadId::new().to_string();
        let event = ev_function_call_with_namespace(&id, "multi_agent_v1", tool, &args.to_string());
        let response = sse(vec![event, ev_completed("tool")]);
        let mock = mount_sse_sequence(&server, vec![response, sse_completed("done")]).await;
        test.submit_text_turn(tool).await?;
        Ok(mock.function_call_output_text(&id).expect("tool output"))
    };

    for _ in 0..=1 {
        let child_request = header("x-openai-subagent", "collab_spawn");
        mount_sse_once_match(&server, child_request, sse_completed("child-done")).await;
        let response = call("spawn_agent", json!({"message": "ephemeral helper"})).await?;
        let spawned: Value = serde_json::from_str(&response)
            .with_context(|| format!("spawn_agent returned {response:?}"))?;
        let child = ThreadId::from_string(spawned["agent_id"].as_str().expect("spawned agent ID"))?;
        let thread = manager.get_thread(child).await?;
        // An ephemeral child only has process-local ownership. Close it while that
        // ownership is still live, and let the tool release its slot for the next spawn.
        wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
        let response = call("close_agent", json!({"target": child})).await?;
        let closed: Value = serde_json::from_str(&response)
            .with_context(|| format!("close_agent returned {response:?}"))?;
        assert_eq!(
            closed,
            json!({"previous_status": {"completed": null}, "response_delivery": "not_applicable"})
        );
        assert!(manager.get_thread(child).await.is_err());
        assert_eq!(
            call("close_agent", json!({"target": child})).await?,
            format!("agent with id {child} not found")
        );
    }

    let mut options = test.start_thread_options().await;
    options.config.ephemeral = false;
    options.history_mode = Some(ThreadHistoryMode::Legacy);
    let mut resume_config = options.config.clone();
    let foreign = manager.start_thread(options).await?;
    let id = foreign.thread_id;
    foreign.thread.ensure_rollout_materialized().await;
    foreign.thread.flush_rollout().await?;
    let denied = format!("agent with id {id} not found");
    let interrupt = json!({"target": id, "message": "hello", "interrupt": true});
    assert_eq!(
        call("send_input", interrupt).await?,
        format!("agent {id} is not controlled by this root; use resume_agent to adopt it")
    );
    assert_eq!(call("close_agent", json!({"target": id})).await?, denied);

    // Explicit UUID resume can adopt an independent root, but cannot take a live
    // child away from another root.
    let child_id = foreign
        .thread
        .spawn_agent(UserAgentSpawnOptions {
            response_handling: UserAgentResponseHandling::Presentation,
            ..Default::default()
        })
        .await?
        .target_thread_id;
    let foreign_child = manager.get_thread(child_id).await?;
    foreign_child.ensure_rollout_materialized().await;
    foreign_child.flush_rollout().await?;
    let child_denied = format!("agent with id {child_id} not found");
    assert_eq!(
        call("resume_agent", json!({"id": child_id})).await?,
        child_denied
    );
    foreign_child.shutdown_and_wait().await?;
    manager.remove_thread(&child_id).await;
    let saved_owner = manager
        .thread_store()
        .read_session_meta(LoadThreadHistoryParams {
            thread_id: child_id,
            include_archived: true,
        })
        .await?
        .session_id;
    assert_eq!(saved_owner, foreign.session_configured.session_id);
    assert_eq!(
        call(
            "send_input",
            json!({"target": child_id, "message": "hello", "interrupt": true}),
        )
        .await?,
        format!("agent {child_id} is not controlled by this root; use resume_agent to adopt it")
    );
    assert_eq!(
        call("close_agent", json!({"target": child_id})).await?,
        child_denied
    );
    assert!(manager.get_thread(child_id).await.is_err());

    let path = foreign.thread.rollout_path().expect("saved rollout");
    let saved = std::fs::read_to_string(&path)?;
    let header = saved.lines().next().context("session header")?;
    let mut header: Value = serde_json::from_str(header)?;
    let meta = &mut header["payload"];
    let parent = test.session_configured.thread_id;
    meta.as_object_mut().unwrap().remove("session_id");
    meta["source"] =
        json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}});

    foreign.thread.shutdown_and_wait().await?;
    manager.remove_thread(&id).await;

    let external = tempfile::tempdir()?;
    let root_filename = path.file_name().context("legacy rollout filename")?;
    let stale_rollout = external.path().join(root_filename);
    std::fs::write(&stale_rollout, format!("{header}\n"))?;
    // When this ID already has a root alias, stale ancestry in the external file
    // cannot replace its ownership or assign it a parent.
    let restored_root = manager
        .resume_legacy_thread_from_rollout(
            resume_config.clone(),
            stale_rollout,
            manager.auth_manager(),
            /*parent_trace*/ None,
            Default::default(),
        )
        .await?;
    assert_eq!(
        (
            restored_root.thread_id,
            restored_root.session_configured.session_id,
            restored_root.thread.session_source().parent_thread_id(),
        ),
        (id, foreign.session_configured.session_id, None),
    );
    restored_root.thread.shutdown_and_wait().await?;
    manager.remove_thread(&id).await;

    // With no managed ID or alias, a genuine pre-session-ID child's external
    // record still recovers ownership from its recorded parent.
    let legacy_child = ThreadId::new();
    header["payload"]["id"] = json!(legacy_child);
    let timestamp_prefix = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|name| name.strip_suffix(&format!("{id}.jsonl")))
        .context("legacy rollout filename with thread ID")?;
    let path = external
        .path()
        .join(format!("{timestamp_prefix}{legacy_child}.jsonl"));
    std::fs::write(&path, format!("{header}\n"))?;
    resume_config.agents_enabled = false;
    let occupied_slot = test
        .codex
        .spawn_agent(UserAgentSpawnOptions::default())
        .await?
        .target_thread_id;
    let error = match manager
        .resume_legacy_thread_from_rollout(
            resume_config.clone(),
            path.clone(),
            manager.auth_manager(),
            /*parent_trace*/ None,
            Default::default(),
        )
        .await
    {
        Ok(_) => anyhow::bail!("restoration unexpectedly admitted an agent above the slot limit"),
        Err(error) => error,
    };
    assert!(matches!(
        error.details(),
        CodexErrorDetails::AgentLimitReached { max_threads: 1 }
    ));
    assert!(manager.get_thread(legacy_child).await.is_err());
    test.codex
        .close_agent(
            &occupied_slot.to_string(),
            UserAgentResponseHandling::Presentation,
        )
        .await?;
    // The failed restoration recorded the verified edge but did not install a runtime.
    // Now retry from the same external file using that authoritative ownership.
    let resumed = manager
        .resume_legacy_thread_from_rollout(
            resume_config,
            path,
            manager.auth_manager(),
            /*parent_trace*/ None,
            Default::default(),
        )
        .await?;
    assert_eq!(
        (
            resumed.thread_id,
            resumed.session_configured.session_id,
            resumed.thread.session_source().parent_thread_id(),
        ),
        (
            legacy_child,
            test.session_configured.session_id,
            Some(parent)
        ),
    );
    Ok(())
}

#[tokio::test]
async fn external_copy_cannot_change_unaliased_managed_root_ownership() -> Result<()> {
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .build_with_auto_env(&server)
        .await?;
    let manager = &test.thread_manager;
    let parent = test.session_configured.thread_id;
    test.codex.ensure_rollout_materialized().await;
    test.codex.flush_rollout().await?;
    manager
        .ensure_agent_alias_namespace_for_thread(parent)
        .await?;

    let mut options = test.start_thread_options().await;
    options.history_mode = Some(ThreadHistoryMode::Legacy);
    let resume_config = options.config.clone();
    let managed = manager.start_thread(options).await?;
    let id = managed.thread_id;
    managed.thread.ensure_rollout_materialized().await;
    managed.thread.flush_rollout().await?;
    let path = managed
        .thread
        .rollout_path()
        .context("managed rollout path")?;
    let saved = std::fs::read_to_string(&path)?;
    let mut header: Value = serde_json::from_str(saved.lines().next().context("session header")?)?;
    header["payload"]["source"] =
        json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}});
    let external = tempfile::tempdir()?;
    let copy = external
        .path()
        .join(path.file_name().context("managed rollout filename")?);
    std::fs::write(&copy, format!("{header}\n"))?;
    managed.thread.shutdown_and_wait().await?;
    assert!(manager.get_thread(id).await?.has_shutdown_status());
    let graph = codex_core::init_state_db(&test.config)
        .await
        .context("open the test's durable agent graph")?;
    assert_eq!(
        graph
            .find_current_agent_alias_by_thread(parent)
            .await?
            .map(|alias| alias.session_id),
        Some(test.session_configured.session_id),
    );
    if let Some(alias) = graph.find_current_agent_alias_by_thread(id).await? {
        assert_eq!(
            (alias.thread_id, alias.session_id, alias.agent_ref),
            (id, managed.session_configured.session_id, 1),
        );
        // Model a managed rollout made before durable aliases existed. The test
        // namespace has only its root alias, with no child edges or transfer history.
        assert!(
            graph
                .discard_fork_agent_alias_reservations(alias.session_id)
                .await?
        );
    }
    let managed_meta = test
        .thread_store
        .read_session_meta(LoadThreadHistoryParams {
            thread_id: id,
            include_archived: true,
        })
        .await?;
    let copied_meta = test
        .thread_store
        .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
            rollout_path: copy.clone(),
            include_archived: true,
            include_history: false,
        })
        .await?;
    assert_eq!(
        (
            managed_meta.id,
            managed_meta.source.parent_thread_id(),
            copied_meta.thread_id,
            copied_meta.source.parent_thread_id(),
        ),
        (id, None, id, Some(parent)),
    );
    // Both a stopped registry entry and an evicted one must use managed disk authority.
    for phase in ["stopped", "evicted"] {
        assert!(
            graph
                .find_current_agent_alias_by_thread(id)
                .await?
                .is_none()
        );
        assert!(graph.find_thread_spawn_parent(id).await?.is_none());
        let error = match manager
            .resume_legacy_thread_from_rollout(
                resume_config.clone(),
                copy.clone(),
                manager.auth_manager(),
                /*parent_trace*/ None,
                Default::default(),
            )
            .await
        {
            Ok(resumed) => anyhow::bail!(
                "expected an ownership conflict for a {phase} root, but resumed under session {} with parent {:?}",
                resumed.session_configured.session_id,
                resumed.thread.session_source().parent_thread_id(),
            ),
            Err(error) => error,
        };
        assert!(
            matches!(
                error.details(),
                CodexErrorDetails::InvalidRequest(message)
                    if message == &format!("selected rollout conflicts with managed ownership of {id}")
            ),
            "unexpected error for {phase} root: {error}",
        );
        manager.remove_thread(&id).await;
    }
    assert_eq!(
        manager.ensure_agent_alias_namespace_for_thread(id).await?,
        managed.session_configured.session_id
    );
    Ok(())
}

use super::session_lifecycle_requests::display_test_thread;
use super::session_lifecycle_requests::recorded_params;
use super::session_lifecycle_requests::start_recording_app_server;
use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn shortcut_skips_closed_and_stale_unavailable_then_attaches_unviewed_idle_agent()
-> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let state_db =
        crate::init_state_db_for_app_server_target(&app.config, &crate::AppServerTarget::Embedded)
            .await?
            .expect("embedded server state database");
    // Both navigation targets need materialized history: display_test_thread only sets
    // local presentation state, and returning to root must attach and hydrate it.
    let root = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2026-01-01T00-00-02",
            "2026-01-01T00:00:02Z",
            "saved root transcript",
            Some(app.config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .map_err(color_eyre::eyre::Report::msg)?,
    )?;
    // Rollout helpers write history, not durable ownership. Seed the same namespace
    // and alias graph that real spawning persists before publishing its runtimes.
    state_db
        .ensure_agent_alias_namespace(root.into())
        .await
        .map_err(color_eyre::eyre::Report::msg)?;
    server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            root,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        )
        .await
        .wrap_err_with(|| format!("load materialized root fixture {root}"))?;
    let foreign = server.start_thread(&app.config).await?.session.thread_id;
    let idle = ThreadId::from_string(
        &app_test_support::create_fake_parented_rollout_with_source(
            app.config.codex_home.as_path(),
            "2026-01-01T00-00-01",
            "2026-01-01T00:00:01Z",
            "saved idle transcript",
            Some(app.config.model_provider_id.as_str()),
            /*git_info*/ None,
            codex_protocol::protocol::SessionSource::SubAgent(
                codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                    parent_thread_id: root,
                    depth: 1,
                    agent_path: Some(
                        codex_protocol::AgentPath::try_from("/root/idle")
                            .map_err(color_eyre::eyre::Report::msg)?,
                    ),
                    agent_nickname: Some("idle".to_string()),
                    agent_role: None,
                },
            ),
            root.into(),
            root,
        )
        .map_err(color_eyre::eyre::Report::msg)?,
    )?;
    state_db
        .activate_agent_alias(codex_state::AgentAliasAllocation {
            session_id: root.into(),
            parent_thread_id: root,
            child_thread_id: idle,
            nickname: Some("idle".to_string()),
            task_path: Some("/root/idle".to_string()),
        })
        .await
        .map_err(color_eyre::eyre::Report::msg)?;
    // Load it on the server without installing its attachment in this App.
    server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            idle,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        )
        .await
        .wrap_err_with(|| format!("load owned idle fixture {idle} under root {root}"))?;
    let closed = ThreadId::new();
    let missing = ThreadId::new();
    let unloaded = ThreadId::from_string(
        &app_test_support::create_fake_parented_rollout_with_source(
            app.config.codex_home.as_path(),
            "2026-01-01T00-00-00",
            "2026-01-01T00:00:00Z",
            "saved closed transcript",
            Some(app.config.model_provider_id.as_str()),
            /*git_info*/ None,
            codex_protocol::protocol::SessionSource::Cli,
            root.into(),
            root,
        )
        .map_err(color_eyre::eyre::Report::msg)?,
    )?;
    let root_thread = server.thread_read(root, /*include_turns*/ false).await?;
    let loaded_thread = server.thread_read(idle, /*include_turns*/ false).await?;
    let foreign_thread = server.thread_read(foreign, /*include_turns*/ false).await?;
    let unloaded_thread = server
        .thread_read(unloaded, /*include_turns*/ false)
        .await?;
    assert_eq!(
        [
            (root_thread.status, root_thread.session_id),
            (loaded_thread.status, loaded_thread.session_id),
            (foreign_thread.status, foreign_thread.session_id),
            (unloaded_thread.status, unloaded_thread.session_id),
        ],
        [
            (
                codex_app_server_protocol::ThreadStatus::Idle,
                root.to_string()
            ),
            (
                codex_app_server_protocol::ThreadStatus::Idle,
                root.to_string()
            ),
            (
                codex_app_server_protocol::ThreadStatus::Idle,
                foreign.to_string()
            ),
            (
                codex_app_server_protocol::ThreadStatus::NotLoaded,
                // Stored-only thread/read defaults session_id to the thread's own ID.
                // Loaded reads above obtain the authoritative session ID from the runtime.
                unloaded.to_string()
            ),
        ]
    );
    app.primary_thread_id = Some(root);
    app.last_subagent_backfill_attempt = Some(root);
    display_test_thread(&mut app, root);
    for (id, name) in [
        (root, "Main"),
        (closed, "closed"),
        (missing, "missing"),
        (unloaded, "unloaded"),
        (foreign, "stale foreign member"),
        (idle, "idle"),
    ] {
        app.upsert_agent_picker_thread(
            id,
            Some(name.to_string()),
            /*agent_role*/ None,
            /*is_closed*/ id == closed,
        );
        if id != root {
            app.threads
                .agent_navigation
                .set_parent_thread_id(id, Some(root));
        }
    }
    assert!(!app.threads.thread_event_channels.contains_key(&idle));
    requests.lock().expect("request recorder lock").clear();
    app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
    )
    .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(idle));
    let resumed = recorded_params(&requests, "thread/resume")
        .into_iter()
        .map(|params| params["threadId"].clone())
        .collect::<Vec<_>>();
    // The current resume response supplies the model and rollout path. Omitted reasoning
    // effort alone does not require a second refresh, and skipped agents are never resumed.
    assert_eq!(resumed, vec![serde_json::json!(idle)]);
    assert_eq!(
        app.threads.agent_navigation.tracked_thread_ids(),
        vec![root, closed, missing, unloaded, foreign, idle]
    );
    // The selected label is the visible result of shortcut navigation; closed picker rows remain.
    insta::assert_snapshot!(
        app.threads.agent_navigation.display_name(idle, Some(root)),
        @"idle"
    );
    requests.lock().expect("request recorder lock").clear();
    app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
    )
    .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(root));
    let resumed = recorded_params(&requests, "thread/resume")
        .into_iter()
        .map(|params| params["threadId"].clone())
        .collect::<Vec<_>>();
    assert_eq!(resumed, vec![serde_json::json!(root)]);
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn unavailable_only_cycle_keeps_current_thread_and_never_resumes() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let root = ThreadId::new();
    let replay_only = ThreadId::new();
    let unavailable = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.last_subagent_backfill_attempt = Some(root);
    display_test_thread(&mut app, root);
    for id in [root, replay_only, unavailable] {
        app.upsert_agent_picker_thread(
            id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
    }
    app.threads
        .agent_navigation
        .set_parent_thread_id(replay_only, Some(root));
    app.ensure_thread_channel(replay_only).mark_replay_only();
    app.threads
        .agent_navigation
        .set_parent_thread_id(unavailable, Some(root));
    requests.lock().expect("request recorder lock").clear();
    while events.try_recv().is_ok() {}
    app.cycle_available_agent(&mut tui, &mut server, AgentNavigationDirection::Next)
        .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(root));
    assert_eq!(
        recorded_params(&requests, "thread/resume"),
        Vec::<serde_json::Value>::new()
    );
    assert_eq!(recorded_params(&requests, "thread/read").len(), 1);
    let history = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 80)))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(history, Vec::<String>::new());
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn failed_cycle_session_refresh_keeps_the_active_channel_and_draft() -> Result<()> {
    use super::session_lifecycle_requests::HistoryCapabilities;
    use super::session_lifecycle_requests::start_recording_app_server_with_history;

    for named_profile in [false, true] {
        let (mut app, _events, _ops) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            HistoryCapabilities::ThreadResumeFails,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides::without_managed_config_for_tests(),
        )
        .await?;
        // The candidate really is loaded in its own namespace. Only its later hydration fails.
        let root = server.start_thread(&app.config).await?.session.thread_id;
        let current = ThreadId::new();
        app.primary_thread_id = Some(root);
        app.last_subagent_backfill_attempt = Some(root);
        for id in [root, current] {
            app.upsert_agent_picker_thread(
                id, /*agent_nickname*/ None, /*agent_role*/ None,
                /*is_closed*/ false,
            );
        }
        app.threads
            .agent_navigation
            .set_parent_thread_id(current, Some(root));
        let current_store = Arc::clone(&app.ensure_thread_channel(current).store);
        display_test_thread(&mut app, current);
        app.chat_widget.insert_str("keep current draft");

        let mut cached = test_thread_session(root, app.config.cwd.to_path_buf());
        cached.model.clear();
        cached.active_permission_profile = named_profile
            .then(|| codex_protocol::models::ActivePermissionProfile::new("saved-profile"));
        let candidate_store = Arc::clone(&app.ensure_thread_channel(root).store);
        candidate_store.lock().await.session = Some(cached);
        requests.lock().expect("request recorder lock").clear();

        app.cycle_available_agent(&mut tui, &mut server, AgentNavigationDirection::Next)
            .await?;

        assert_eq!(app.current_displayed_thread_id(), Some(current));
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "keep current draft"
        );
        assert!(
            app.active_thread_channel()
                .is_some_and(|channel| Arc::ptr_eq(&channel.store, &current_store))
        );
        let candidate = &app.threads.thread_event_channels[&root];
        assert!(Arc::ptr_eq(&candidate.store, &candidate_store));
        assert_eq!(candidate.attachment(), ThreadEventAttachment::Live);
        assert_eq!(
            recorded_params(&requests, "thread/resume")
                .into_iter()
                .map(|params| params["threadId"].clone())
                .collect::<Vec<_>>(),
            vec![serde_json::json!(root)]
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn closing_saved_chat_is_not_selected_by_either_navigation_mode() -> Result<()> {
    use crate::app::agent_cycling::AgentThreadSelectionMode;
    use crate::app::side::SideThreadState;

    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let root = ThreadId::new();
    let child = ThreadId::new();
    let close_request = uuid::Uuid::new_v4();
    app.primary_thread_id = Some(root);
    let active_store = Arc::clone(&app.ensure_thread_channel(root).store);
    display_test_thread(&mut app, root);
    app.chat_widget.insert_str("retain draft during close");
    let mut side = SideThreadState::new(root);
    side.close_request = Some(close_request);
    app.threads.side_threads.insert(child, side);
    requests.lock().expect("request recorder lock").clear();
    for mode in [
        AgentThreadSelectionMode::Inspect,
        AgentThreadSelectionMode::AvailableOnly,
    ] {
        assert!(
            !app.select_agent_thread_with_mode(&mut tui, &mut server, child, mode)
                .await?
        );
        assert_eq!(app.current_displayed_thread_id(), Some(root));
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "retain draft during close"
        );
        assert_eq!(
            app.threads.side_threads[&child].close_request,
            Some(close_request)
        );
        assert!(
            app.active_thread_channel()
                .is_some_and(|channel| Arc::ptr_eq(&channel.store, &active_store))
        );
    }
    assert_eq!(
        recorded_params(&requests, "thread/read"),
        Vec::<serde_json::Value>::new()
    );
    assert_eq!(
        recorded_params(&requests, "thread/resume"),
        Vec::<serde_json::Value>::new()
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

use super::*;
use crate::app::App;
use crate::app::agent_observation_display::AgentResponseObservationBinding;
use crate::render::renderable::Renderable;
use codex_app_server_protocol::AgentResponseHandling;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadStatusChangedNotification;
use color_eyre::eyre::Result;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::layout::Size;

fn child_thread(
    app: &App,
    root: ThreadId,
    child: ThreadId,
    status: ThreadStatus,
) -> codex_app_server_protocol::Thread {
    codex_app_server_protocol::Thread {
        attached_to_thread_id: None,
        environments: None,
        daybreak_enabled: None,
        daybreak_program_propagation_enrolled: None,
        originator: None,
        id: child.to_string(),
        extra: None,
        session_id: root.to_string(),
        forked_from_id: None,
        parent_thread_id: Some(root.to_string()),
        preview: String::new(),
        ephemeral: false,
        section: None,
        section_entered_at: None,
        project_id: None,
        history_mode: Default::default(),
        model_provider: "test".to_string(),
        model: None,
        reasoning_effort: None,
        created_at: 0,
        updated_at: 0,
        recency_at: None,
        status,
        path: None,
        cwd: app.config.cwd.clone().into(),
        cli_version: "test".to_string(),
        source: codex_app_server_protocol::SessionSource::Unknown,
        can_accept_direct_input: None,
        thread_source: None,
        agent_nickname: None,
        agent_role: None,
        git_info: None,
        name: None,
        turns: Vec::new(),
    }
}

fn activity_rows(app: &App) -> String {
    let width = 100;
    let area = Rect::new(
        /*x*/ 0,
        /*y*/ 0,
        width,
        app.chat_widget.desired_height(width),
    );
    let mut buffer = Buffer::empty(area);
    app.chat_widget.render(area, &mut buffer);
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .filter(|line| line.contains("/agent to view"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn live_status_notifications_update_idle_footer_and_switches_rescope_it() {
    let mut app = crate::app::test_support::make_test_app().await;
    let root = ThreadId::new();
    let child = ThreadId::new();
    let second = ThreadId::new();
    let other_root = ThreadId::new();
    let other_child = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    for (id, parent) in [
        (root, None),
        (second, Some(root)),
        (other_root, None),
        (other_child, Some(other_root)),
    ] {
        app.threads.agent_navigation.upsert(
            id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
        app.threads
            .agent_navigation
            .set_parent_thread_id(id, parent);
    }
    app.threads.agent_navigation.note_response_observation(
        root,
        child,
        AgentResponseObservationBinding::NextTurn,
        Some(AgentResponseHandling::Wake),
    );
    app.threads
        .agent_navigation
        .reserve_prompt_response(root, child);
    let startup_policy = app
        .threads
        .agent_navigation
        .response_observation(root, child);
    app.enqueue_thread_notification(
        child,
        ServerNotification::ThreadStarted(codex_app_server_protocol::ThreadStartedNotification {
            thread: child_thread(
                &app,
                root,
                child,
                ThreadStatus::Active {
                    active_flags: Vec::new(),
                },
            ),
        }),
    )
    .await
    .expect("startup status");
    assert_eq!(
        app.threads.agent_navigation.parent_thread_id(child),
        Some(root)
    );
    assert_eq!(
        (
            app.threads
                .agent_navigation
                .response_observation(root, child),
            app.threads.agent_navigation.reserved_prompt_source(child),
        ),
        (startup_policy, Some(root)),
        "startup liveness must not consume a future-turn policy"
    );
    insta::assert_snapshot!(activity_rows(&app), @"  1 agent running · /agent to view");
    for id in [child, second, other_child] {
        app.enqueue_thread_notification(
            id,
            ServerNotification::ThreadStatusChanged(ThreadStatusChangedNotification {
                thread_id: id.to_string(),
                status: ThreadStatus::Active {
                    active_flags: Vec::new(),
                },
            }),
        )
        .await
        .expect("live status");
    }
    assert!(!app.chat_widget.is_user_turn_pending_or_running());
    insta::assert_snapshot!(activity_rows(&app), @"  2 agents running · /agent to view");
    app.bind_thread_view(Some(child));
    app.sync_active_agent_label();
    insta::assert_snapshot!(activity_rows(&app), @"  1 agent running · /agent to view");

    app.bind_thread_view(Some(root));
    for (id, status) in [
        (child, ThreadStatus::Idle),
        (second, ThreadStatus::NotLoaded),
    ] {
        app.enqueue_thread_notification(
            id,
            ServerNotification::ThreadStatusChanged(ThreadStatusChangedNotification {
                thread_id: id.to_string(),
                status,
            }),
        )
        .await
        .expect("finish/unload");
    }
    insta::assert_snapshot!(activity_rows(&app), @"");
    app.threads.agent_navigation.record_sub_agent_activity(
        crate::multi_agents::SubAgentActivityDisplay {
            thread_id: second,
            agent_path: "/root/second".to_string(),
            is_running_hint: true,
        },
    );
    app.sync_active_agent_label();
    assert_eq!(
        activity_rows(&app),
        "",
        "late activity cannot revive an unloaded agent"
    );
    app.primary_thread_id = Some(other_root);
    app.bind_thread_view(Some(other_root));
    app.sync_active_agent_label();
    insta::assert_snapshot!(activity_rows(&app), @"  1 agent running · /agent to view");
    app.mark_agent_picker_thread_closed(other_child);
    insta::assert_snapshot!(activity_rows(&app), @"");
    assert!(!app.chat_widget.is_user_turn_pending_or_running());
}

#[tokio::test]
async fn generic_status_preserves_bound_and_next_turn_policies_and_reserved_source() {
    let mut app = crate::app::test_support::make_test_app().await;
    let root = ThreadId::new();
    let child = ThreadId::new();
    let observer = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    app.threads.agent_navigation.upsert(
        child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.threads
        .agent_navigation
        .set_parent_thread_id(child, Some(root));
    app.threads.agent_navigation.note_response_observation(
        root,
        child,
        AgentResponseObservationBinding::NextTurn,
        Some(AgentResponseHandling::Wake),
    );
    app.threads.agent_navigation.note_response_observation(
        observer,
        child,
        AgentResponseObservationBinding::Bound,
        Some(AgentResponseHandling::new(
            /*commentary*/ false,
            codex_app_server_protocol::AgentFinalResponseHandling::Presentation,
            /*target_messages*/ false,
            /*queue_input*/ true,
        )),
    );
    app.threads
        .agent_navigation
        .reserve_prompt_response(root, child);
    let expected = (
        app.threads
            .agent_navigation
            .response_observation(root, child),
        app.threads
            .agent_navigation
            .response_observation(observer, child),
        app.threads.agent_navigation.reserved_prompt_source(child),
    );
    for status in [
        ThreadStatus::Active {
            active_flags: Vec::new(),
        },
        ThreadStatus::Idle,
        ThreadStatus::NotLoaded,
        ThreadStatus::Active {
            active_flags: Vec::new(),
        },
    ] {
        let running = matches!(status, ThreadStatus::Active { .. });
        app.enqueue_thread_notification(
            child,
            ServerNotification::ThreadStatusChanged(ThreadStatusChangedNotification {
                thread_id: child.to_string(),
                status,
            }),
        )
        .await
        .expect("generic status");
        assert_eq!(
            app.threads
                .agent_navigation
                .running_agent_count(Some(root), Some(root)),
            usize::from(running)
        );
        assert_eq!(
            (
                app.threads
                    .agent_navigation
                    .response_observation(root, child),
                app.threads
                    .agent_navigation
                    .response_observation(observer, child),
                app.threads.agent_navigation.reserved_prompt_source(child),
            ),
            expected,
            "visual liveness cannot bind NextTurn f or discard independent queued x"
        );
    }
}

#[tokio::test]
async fn resumed_footer_counts_a_discovered_active_alias_until_a_newer_stop() -> Result<()> {
    let mut app = Box::pin(crate::app::test_support::make_test_app()).await;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let root = ThreadId::new();
    let child = ThreadId::new();
    let session = crate::app::tests::test_thread_session(root, app.config.cwd.to_path_buf());
    app.bind_test_backend(server.backend_id());
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    assert_eq!(app.active_thread_id(), Some(root));

    let size = Size::new(/*width*/ 100, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut footer = |app: &mut App| -> Result<String> {
        let frame = crate::app::test_support::side_frame(app, &mut tui, size)?;
        Ok(frame
            .lines()
            .filter(|line| line.contains("/agent to view"))
            .collect::<Vec<_>>()
            .join("\n"))
    };
    assert!(footer(&mut app)?.is_empty());

    let active = ThreadStatus::Active {
        active_flags: Vec::new(),
    };
    let mut thread = child_thread(&app, root, child, active.clone());
    thread.source = codex_app_server_protocol::SessionSource::SubAgent(
        codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            parent_thread_id: root,
            depth: 1,
            agent_path: None,
            agent_nickname: None,
            agent_role: None,
        },
    );
    let picker_result = |status, state| {
        let mut thread = thread.clone();
        thread.status = status;
        crate::app_event::AgentPickerRefresh {
            threads: vec![thread],
            aliases: Some(vec![codex_app_server_protocol::AgentAlias {
                thread_id: child.to_string(),
                agent_ref: "2".to_string(),
                nickname: None,
                task_path: None,
                state,
            }]),
            ..Default::default()
        }
    };
    let begin_refresh = |app: &mut App| {
        app.threads
            .agent_navigation
            .begin_picker_refresh(root)
            .expect("new picker request")
    };
    let request_id = begin_refresh(&mut app);
    app.apply_agent_picker_thread_refresh(
        &server,
        root,
        request_id,
        Ok(picker_result(active.clone(), AgentAliasState::Active)),
    );
    assert!(app.threads.agent_navigation.is_subagent(child));
    let running_footer = footer(&mut app)?;
    insta::assert_snapshot!(running_footer.as_str(), @"  1 agent running · /agent to view");

    let request_id = begin_refresh(&mut app);
    // Keep the child discovered-only: a live channel would suppress the stale result regardless
    // of whether the picker tracks that a newer stop occurred.
    app.threads.agent_navigation.mark_stopped(child);
    app.sync_active_agent_label();
    assert!(footer(&mut app)?.is_empty());

    app.apply_agent_picker_thread_refresh(
        &server,
        root,
        request_id,
        Ok(picker_result(active, AgentAliasState::Active)),
    );
    assert!(footer(&mut app)?.is_empty());

    let request_id = begin_refresh(&mut app);
    app.apply_agent_picker_thread_refresh(
        &server,
        root,
        request_id,
        Ok(picker_result(
            ThreadStatus::NotLoaded,
            AgentAliasState::Closed,
        )),
    );
    assert!(
        app.threads
            .agent_navigation
            .get(&child)
            .is_some_and(|entry| entry.is_closed)
    );
    let request_id = begin_refresh(&mut app);
    let stale_closed = picker_result(ThreadStatus::NotLoaded, AgentAliasState::Closed);
    // Apply the local effects of an acknowledged resume and its subsequent running status while
    // the older inventory result is outstanding.
    app.upsert_agent_picker_thread(
        child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.threads.agent_navigation.upsert_alias(
        child,
        /*agent_ref*/ 2,
        /*nickname*/ None,
        AgentAliasState::Active,
    );
    app.threads.agent_navigation.mark_running(child);
    app.sync_active_agent_label();
    assert_eq!(footer(&mut app)?, running_footer);

    app.apply_agent_picker_thread_refresh(&server, root, request_id, Ok(stale_closed));
    assert_eq!(
        app.threads
            .agent_navigation
            .alias(child)
            .map(|alias| alias.state),
        Some(AgentAliasState::Active)
    );
    assert_eq!(footer(&mut app)?, running_footer);
    Ok(())
}

#[tokio::test]
async fn picker_status_refresh_preserves_response_policies_and_rejects_late_activity() {
    let mut app = Box::pin(crate::app::test_support::make_test_app()).await;
    let app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await
    .expect("embedded app server");
    let root = ThreadId::new();
    let child = ThreadId::new();
    let observer = ThreadId::new();
    app.primary_thread_id = Some(root);
    app.bind_thread_view(Some(root));
    for id in [root, child] {
        app.threads.agent_navigation.upsert(
            id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
    }
    app.threads
        .agent_navigation
        .set_parent_thread_id(child, Some(root));
    app.threads.agent_navigation.mark_running(child);
    app.threads.agent_navigation.note_response_observation(
        root,
        child,
        AgentResponseObservationBinding::NextTurn,
        Some(AgentResponseHandling::Wake),
    );
    app.threads.agent_navigation.note_response_observation(
        observer,
        child,
        AgentResponseObservationBinding::Bound,
        Some(AgentResponseHandling::new(
            /*commentary*/ false,
            codex_app_server_protocol::AgentFinalResponseHandling::Presentation,
            /*target_messages*/ false,
            /*queue_input*/ true,
        )),
    );
    app.threads
        .agent_navigation
        .reserve_prompt_response(root, child);
    let expected = (
        app.threads
            .agent_navigation
            .response_observation(root, child),
        app.threads
            .agent_navigation
            .response_observation(observer, child),
        app.threads.agent_navigation.reserved_prompt_source(child),
    );
    for status in [ThreadStatus::Idle, ThreadStatus::NotLoaded] {
        let request_id = app
            .threads
            .agent_navigation
            .begin_picker_refresh(root)
            .expect("refresh id");
        let thread = child_thread(&app, root, child, status);
        let aliases = [(root, "1"), (child, "2")]
            .into_iter()
            .map(|(id, agent_ref)| codex_app_server_protocol::AgentAlias {
                thread_id: id.to_string(),
                agent_ref: agent_ref.to_string(),
                nickname: None,
                task_path: None,
                state: AgentAliasState::Active,
            })
            .collect();
        app.apply_agent_picker_thread_refresh(
            &app_server,
            root,
            request_id,
            Ok(crate::app_event::AgentPickerRefresh {
                threads: vec![thread],
                aliases: Some(aliases),
                archived_threads: Default::default(),
                queued: None,
            }),
        );
        assert_eq!(
            (
                app.threads
                    .agent_navigation
                    .response_observation(root, child),
                app.threads
                    .agent_navigation
                    .response_observation(observer, child),
                app.threads.agent_navigation.reserved_prompt_source(child),
            ),
            expected,
            "a generic picker snapshot cannot retire an exact-turn subscription",
        );
        assert_eq!(activity_rows(&app), "");
        app.threads.agent_navigation.record_sub_agent_activity(
            crate::multi_agents::SubAgentActivityDisplay {
                thread_id: child,
                agent_path: "/root/child".to_string(),
                is_running_hint: true,
            },
        );
        app.sync_active_agent_label();
        assert_eq!(
            activity_rows(&app),
            "",
            "late activity cannot revive snapshot-stopped work"
        );
        assert!(!app.chat_widget.is_user_turn_pending_or_running());
    }
}

#[test]
fn count_follows_lifecycle_current_thread_and_root_scope() {
    let mut state = AgentNavigationState::default();
    let root = ThreadId::new();
    let child = ThreadId::new();
    let grandchild = ThreadId::new();
    let other_root = ThreadId::new();
    let other_child = ThreadId::new();
    for (id, parent) in [
        (root, None),
        (child, Some(root)),
        (grandchild, Some(child)),
        (other_root, None),
        (other_child, Some(other_root)),
    ] {
        state.upsert(
            id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
        state.set_parent_thread_id(id, parent);
        state.mark_running(id);
    }
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 2);
    assert_eq!(state.running_agent_count(Some(root), Some(child)), 1);
    assert_eq!(
        state.running_agent_count(Some(other_root), Some(other_root)),
        1
    );
    state.mark_stopped(child);
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 1);
    state.mark_closed(grandchild);
    state.mark_running(grandchild);
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 0);
    state.mark_running(child);
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 1);
    state.remove(child);
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 0);
    assert_eq!(state.running_agent_count(/*root*/ None, Some(root)), 0);
}

#[test]
fn active_root_aliases_supply_membership_before_parent_metadata_arrives() {
    let mut state = AgentNavigationState::default();
    let root = ThreadId::new();
    let child = ThreadId::new();
    for (id, agent_ref) in [(root, 1), (child, 2)] {
        state.upsert(
            id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
        state.aliases.insert(
            id,
            super::super::AgentAliasEntry {
                agent_ref,
                nickname: None,
                task_path: None,
                state: AgentAliasState::Active,
            },
        );
        state.mark_running(id);
    }
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 1);
    assert_eq!(
        state.running_agent_count(Some(ThreadId::new()), Some(root)),
        0
    );
    state.aliases.get_mut(&child).expect("alias").state = AgentAliasState::Transferred;
    assert_eq!(state.running_agent_count(Some(root), Some(root)), 0);
}

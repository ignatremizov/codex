use super::*;
use pretty_assertions::assert_eq;

fn capacity_retry(turn_id: &str, retry_at: i64) -> ServerNotification {
    ServerNotification::Error(ErrorNotification {
        error: AppServerTurnError {
            misalignment: None,
            message: "Model at capacity. Retrying... 1/5".into(),
            codex_error_info: Some(CodexErrorInfo::ServerOverloaded),
            additional_details: None,
        },
        will_retry: true,
        retry_at: Some(retry_at),
        thread_id: String::new(),
        turn_id: turn_id.into(),
    })
}

#[tokio::test]
async fn capacity_retry_countdown_resets_recovers_and_interrupts() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    chat.handle_server_notification(
        capacity_retry("turn-1", /*retry_at*/ 0),
        /*replay_kind*/ None,
    );
    assert!(render_bottom_popup(&chat, /*width*/ 100).contains("0s left"));
    let owner = Some(StatusCountdownOwner::ModelRetry {
        turn_id: "turn-1".into(),
    });
    assert_eq!(chat.status_state.countdown_owner, owner);
    chat.handle_server_notification(
        ServerNotification::Warning(codex_app_server_protocol::WarningNotification {
            thread_id: None,
            message: "An unrelated background warning".into(),
        }),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.status_state.countdown_owner, owner);
    assert_eq!(
        chat.status_state.current_status.header,
        "Model at capacity. Retrying... 1/5"
    );
    chat.handle_server_notification(
        capacity_retry("turn-1", chrono::Utc::now().timestamp() + 600),
        /*replay_kind*/ None,
    );
    assert!(!render_bottom_popup(&chat, /*width*/ 100).contains("(0s left"));
    chat.handle_server_notification(
        capacity_retry("old-turn", /*retry_at*/ 0),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.status_state.countdown_owner, owner);
    chat.handle_server_notification(
        capacity_retry("turn-1", /*retry_at*/ 0),
        Some(ReplayKind::ThreadSnapshot),
    );
    assert!(!render_bottom_popup(&chat, /*width*/ 100).contains("(0s left"));
    chat.handle_server_notification(
        ServerNotification::AgentMessageDelta(
            codex_app_server_protocol::AgentMessageDeltaNotification {
                thread_id: String::new(),
                turn_id: "turn-1".into(),
                item_id: "message".into(),
                delta: "Recovered".into(),
            },
        ),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.status_state.countdown_owner, None);
    chat.handle_server_notification(
        capacity_retry("turn-1", /*retry_at*/ 0),
        /*replay_kind*/ None,
    );
    handle_turn_interrupted(&mut chat, "turn-1");
    assert_eq!(chat.status_state.countdown_owner, None);
    chat.handle_server_notification(
        capacity_retry("turn-1", /*retry_at*/ 0),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.status_state.countdown_owner, None);
    handle_turn_started(&mut chat, "turn-2");
    chat.handle_server_notification(
        capacity_retry("turn-2", /*retry_at*/ 0),
        /*replay_kind*/ None,
    );
    chat.finalize_replayed_process_tracking();
    assert_eq!(chat.status_state.countdown_owner, None);
}

#[tokio::test]
async fn capacity_retry_for_another_thread_cannot_replace_current_countdown() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    handle_turn_started(&mut chat, "turn-1");
    let ServerNotification::Error(mut error) = capacity_retry("turn-1", /*retry_at*/ 0) else {
        unreachable!()
    };
    error.thread_id = thread_id.to_string();
    chat.handle_server_notification(
        ServerNotification::Error(error.clone()),
        /*replay_kind*/ None,
    );
    let owner = Some(StatusCountdownOwner::ModelRetry {
        turn_id: "turn-1".into(),
    });
    assert_eq!(chat.status_state.countdown_owner, owner);
    error.thread_id = ThreadId::new().to_string();
    error.retry_at = Some(chrono::Utc::now().timestamp() + 600);
    chat.handle_server_notification(ServerNotification::Error(error), /*replay_kind*/ None);
    assert_eq!(chat.status_state.countdown_owner, owner);
    assert!(render_bottom_popup(&chat, /*width*/ 100).contains("0s left"));
}

#[tokio::test]
async fn capacity_failure_and_following_failed_completion_keep_queue_paused() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn-1");
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("dependent follow-up").into());
    let ServerNotification::Error(mut error) = capacity_retry("turn-1", /*retry_at*/ 0) else {
        unreachable!()
    };
    error.will_retry = false;
    error.retry_at = None;
    chat.handle_server_notification(ServerNotification::Error(error), /*replay_kind*/ None);
    assert_eq!(chat.input_queue.queued_user_messages.len(), 1);
    assert!(chat.input_queue.recovered_queue);
    chat.handle_server_notification(
        ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: String::new(),
            turn: app_server_turn(
                "turn-1",
                AppServerTurnStatus::Failed,
                /*duration_ms*/ None,
                /*error*/ None,
            ),
        }),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.input_queue.queued_user_messages.len(), 1);
    assert!(ops.try_recv().is_err());
}

#[tokio::test]
async fn unchanged_countdown_deadlines_do_not_schedule_another_frame() {
    let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
    let (mut chat, _rx, _ops) = make_chatwidget_manual_with_auth(
        /*model_override*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
        frame_requester,
    )
    .await;
    chat.on_task_started();
    while draw_rx.try_recv().is_ok() {}
    let deadline = Instant::now() + Duration::from_secs(/*secs*/ 10);
    for (next, changed) in [
        (None, false),
        (Some(deadline), true),
        (Some(deadline), false),
        (None, true),
        (None, false),
    ] {
        chat.bottom_pane.update_status_countdown_deadline(next);
        assert_eq!(draw_rx.try_recv().is_ok(), changed);
        assert!(matches!(
            draw_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
}

fn poll(chat: &mut ChatWidget, item_id: &str, process_id: &str, deadline_at_ms: Option<i64>) {
    chat.handle_server_notification(
        ServerNotification::TerminalInteraction(
            codex_app_server_protocol::TerminalInteractionNotification {
                thread_id: chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                turn_id: "turn-1".into(),
                item_id: item_id.into(),
                process_id: process_id.into(),
                stdin: String::new(),
                deadline_at_ms,
                wait: None,
            },
        ),
        /*replay_kind*/ None,
    );
}

fn future_deadline() -> i64 {
    chrono::Utc::now().timestamp_millis() + 600_000
}

#[tokio::test]
async fn poll_clear_and_old_process_completion_cannot_clear_new_incarnation() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    let mut old = begin_unified_exec_startup(&mut chat, "old-item", "proc", "sleep 60");
    poll(&mut chat, "old-item", "proc", Some(future_deadline()));
    begin_unified_exec_startup(&mut chat, "new-item", "proc", "sleep 120");
    poll(&mut chat, "new-item", "proc", Some(future_deadline()));
    let expected = Some(StatusCountdownOwner::UnifiedExec {
        turn_id: "turn-1".to_string(),
        item_id: "new-item".to_string(),
        process_id: "proc".to_string(),
    });
    assert_eq!(chat.status_state.countdown_owner, expected);
    let header = chat.status_state.current_status.clone();
    poll(&mut chat, "old-item", "proc", /*deadline_at_ms*/ None);
    if let AppServerThreadItemPayload::CommandExecution { status, .. } = &mut old {
        *status = AppServerCommandExecutionStatus::Completed;
    }
    handle_exec_end(&mut chat, old);
    assert_eq!(chat.status_state.countdown_owner, expected);
    assert_eq!(chat.status_state.current_status, header);
    assert_eq!(
        chat.unified_exec_processes
            .iter()
            .map(|process| process.call_id.as_str())
            .collect::<Vec<_>>(),
        vec!["new-item"]
    );
    poll(&mut chat, "new-item", "proc", /*deadline_at_ms*/ None);
    assert_eq!(chat.status_state.countdown_owner, None);
    assert!(!render_bottom_popup(&chat, /*width*/ 100).contains(" left"));
}

#[tokio::test]
async fn countdown_survives_hidden_row_but_not_status_replacement_or_compaction() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    begin_unified_exec_startup(&mut chat, "item", "proc", "sleep 60");
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    let owner = chat.status_state.countdown_owner.clone();
    chat.bottom_pane.hide_status_indicator();
    chat.bottom_pane.ensure_status_indicator();
    let status = chat.status_state.current_status.clone();
    chat.set_status(
        status.header,
        status.details,
        StatusDetailsCapitalization::Preserve,
        status.details_max_lines,
    );
    assert_eq!(chat.status_state.countdown_owner, owner);
    assert!(render_bottom_popup(&chat, /*width*/ 100).contains(" left"));
    chat.set_status_header("Thinking".to_string());
    assert_eq!(chat.status_state.countdown_owner, None);
    chat.status_state
        .pending_guardian_review_status
        .start_or_update("review".into(), "command".into());
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    assert_eq!(chat.status_state.countdown_owner, None);
    chat.status_state.pending_guardian_review_status.clear();
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    chat.on_context_compaction_started("compact".into(), "turn-1".into(), Duration::ZERO);
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    assert_eq!(chat.status_state.countdown_owner, None);
    assert!(!render_bottom_popup(&chat, /*width*/ 100).contains(" left"));
}

#[tokio::test]
async fn replay_and_stale_turn_notifications_never_arm_countdown() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    let item = begin_unified_exec_startup(&mut chat, "item", "proc", "sleep 60");
    let start = ItemStartedNotification {
        deadline_at_ms: Some(future_deadline()),
        ..ItemStartedNotification::new(
            chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
            "turn-1".into(),
            item,
            /*started_at_ms*/ 0,
        )
    };
    for replay_kind in [
        ReplayKind::ThreadSnapshot,
        ReplayKind::ResumeInitialMessages,
    ] {
        chat.handle_server_notification(
            ServerNotification::ItemStarted(start.clone()),
            Some(replay_kind),
        );
        assert_eq!(chat.status_state.countdown_owner, None);
    }
    handle_turn_started(&mut chat, "turn-2");
    begin_unified_exec_startup(&mut chat, "current-item", "current-proc", "sleep 120");
    chat.on_terminal_interaction(codex_app_server_protocol::TerminalInteractionNotification {
        thread_id: chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
        turn_id: "turn-2".into(),
        item_id: "current-item".into(),
        process_id: "current-proc".into(),
        stdin: String::new(),
        deadline_at_ms: Some(future_deadline()),
        wait: None,
    });
    let owner = chat.status_state.countdown_owner.clone();
    let status = chat.status_state.current_status.clone();
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    chat.handle_server_notification(
        ServerNotification::ItemStarted(start),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.status_state.countdown_owner, owner);
    assert_eq!(chat.status_state.current_status, status);
}

#[tokio::test]
async fn terminal_replay_preserves_stdin_history_without_mutating_live_countdown() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    begin_unified_exec_startup(&mut chat, "item", "proc", "sleep 60");
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    let owner = chat.status_state.countdown_owner.clone();
    drain_insert_history(&mut rx);
    for stdin in ["", "replayed stdin"] {
        chat.handle_server_notification(
            ServerNotification::TerminalInteraction(
                codex_app_server_protocol::TerminalInteractionNotification {
                    thread_id: chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                    turn_id: "turn-1".into(),
                    item_id: "item".into(),
                    process_id: "proc".into(),
                    stdin: stdin.into(),
                    deadline_at_ms: Some(future_deadline()),
                    wait: None,
                },
            ),
            Some(ReplayKind::ThreadSnapshot),
        );
    }
    assert_eq!(chat.status_state.countdown_owner, owner);
    let active = chat
        .transcript
        .active_cell
        .as_ref()
        .expect("live command activity cell");
    let history = active.transcript_lines(/*width*/ 80);
    assert!(
        history
            .iter()
            .any(|line| line.to_string().contains("replayed stdin"))
    );
    assert!(drain_insert_history_transcript(&mut rx).is_empty());
}

#[tokio::test]
async fn live_start_without_estimate_replaces_countdown_but_unrelated_terminal_clear_does_not() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    begin_unified_exec_startup(&mut chat, "A", "proc-A", "sleep 60");
    begin_unified_exec_startup(&mut chat, "B", "proc-B", "sleep 120");
    poll(&mut chat, "A", "proc-A", Some(future_deadline()));
    let owner = chat.status_state.countdown_owner.clone();
    poll(&mut chat, "B", "proc-B", /*deadline_at_ms*/ None);
    assert_eq!(chat.status_state.countdown_owner, owner);
    begin_unified_exec_startup(&mut chat, "C", "proc-C", "sleep 180");
    assert_eq!(chat.status_state.countdown_owner, None);
    poll(&mut chat, "A", "proc-A", Some(future_deadline()));
    chat.handle_server_notification(
        ServerNotification::ItemStarted(ItemStartedNotification {
            deadline_at_ms: None,
            ..ItemStartedNotification::new(
                chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                "turn-1".into(),
                AppServerThreadItemPayload::CollabAgentToolCall {
                    lifecycle: None,
                    mailbox_input: None,
                    id: "wait".into(),
                    tool: AppServerCollabAgentTool::Wait,
                    status: AppServerCollabAgentToolCallStatus::InProgress,
                    observe_commentary: None,
                    wake_on_completion: None,
                    target_messages: None,
                    queue_input: None,
                    input_batch: None,
                    sender_thread_id: ThreadId::new().to_string(),
                    receiver_thread_ids: Vec::new(),
                    receiver_agents: Vec::new(),
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
                    agents_states: HashMap::new(),
                },
                /*started_at_ms*/ 0,
            )
        }),
        /*replay_kind*/ None,
    );
    assert_eq!(chat.status_state.countdown_owner, None);
}

#[tokio::test]
async fn interruption_clears_countdown_even_while_mcp_keeps_row_running() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    chat.on_mcp_server_status_updated(McpServerStatusUpdatedNotification {
        thread_id: chat.thread_id.map(|id| id.to_string()),
        environment_id: None,
        duration_ms: None,
        name: "pending".into(),
        status: McpServerStartupState::Starting,
        error: None,
        failure_reason: None,
    });
    begin_unified_exec_startup(&mut chat, "item", "proc", "sleep 60");
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    assert!(chat.status_state.countdown_owner.is_some());
    chat.finalize_turn();
    assert!(chat.bottom_pane.is_task_running());
    assert_eq!(chat.status_state.countdown_owner, None);
    poll(&mut chat, "item", "proc", Some(future_deadline()));
    assert_eq!(chat.status_state.countdown_owner, None);
    assert!(!render_bottom_popup(&chat, /*width*/ 100).contains(" left"));
}

#[tokio::test]
async fn finishing_old_agent_wait_preserves_new_wait_header_and_countdown() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    let wait = |id: &str, status| AppServerThreadItemPayload::CollabAgentToolCall {
        lifecycle: None,
        mailbox_input: None,
        id: id.into(),
        tool: AppServerCollabAgentTool::Wait,
        status,
        observe_commentary: None,
        wake_on_completion: None,
        target_messages: None,
        queue_input: None,
        input_batch: None,
        sender_thread_id: ThreadId::new().to_string(),
        receiver_thread_ids: Vec::new(),
        receiver_agents: Vec::new(),
        prompt: None,
        model: None,
        reasoning_effort: None,
        agents_states: HashMap::new(),
    };
    chat.on_collab_agent_tool_call(
        wait("A", AppServerCollabAgentToolCallStatus::InProgress),
        Some(future_deadline()),
        "turn-1",
        ThreadItemRenderSource::Live,
    );
    chat.on_collab_agent_tool_call(
        wait("B", AppServerCollabAgentToolCallStatus::InProgress),
        Some(future_deadline()),
        "turn-1",
        ThreadItemRenderSource::Live,
    );
    let owner = chat.status_state.countdown_owner.clone();
    let status = chat.status_state.current_status.clone();
    chat.on_collab_agent_tool_call(
        wait("A", AppServerCollabAgentToolCallStatus::Completed),
        /*deadline_at_ms*/ None,
        "turn-1",
        ThreadItemRenderSource::Live,
    );
    assert_eq!(chat.status_state.countdown_owner, owner);
    assert_eq!(chat.status_state.current_status, status);
    chat.on_collab_agent_tool_call(
        wait("B", AppServerCollabAgentToolCallStatus::Completed),
        /*deadline_at_ms*/ None,
        "turn-1",
        ThreadItemRenderSource::Live,
    );
    assert_eq!(chat.status_state.countdown_owner, None);
}

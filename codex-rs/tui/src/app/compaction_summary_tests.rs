use super::*;
use crate::app::test_support::side_frame;
use crate::app::tests::make_test_app_with_channels;
use crate::app::tests::test_thread_session;
use crate::app::tests::test_turn;
use crate::history_cell::HistoryRenderMode;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ItemStartedNotification;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnStartedNotification;
use pretty_assertions::assert_eq;

const TURN: &str = "compacted-turn";
const ITEM: &str = "context-checkpoint";
const SUMMARY: &str = "Continue with the remaining checks.";
const LATER_ROW: &str = "Work continued before the summary.";

fn compaction(summary_pending: bool, summary: Option<&str>) -> ThreadItemPayload {
    ThreadItemPayload::ContextCompaction {
        id: ITEM.to_string(),
        summary_pending,
        summary: summary.map(str::to_string),
        message: None,
        decode_error: None,
        available_skills: Vec::new(),
    }
}

fn settled_update(thread_id: ThreadId, turn: &str, summary: Option<&str>) -> ServerNotification {
    ServerNotification::ContextCompactionSummaryUpdated(
        ContextCompactionSummaryUpdatedNotification {
            thread_id: thread_id.to_string(),
            turn_id: turn.to_string(),
            item: ThreadItem::untimed(compaction(/*summary_pending*/ false, summary)),
        },
    )
}

fn compaction_excerpt(frame: &str) -> String {
    frame
        .lines()
        .skip_while(|line| !line.contains("Context compacted"))
        .take_while(|line| !line.contains(LATER_ROW))
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn drain_end_to_end(
    app: &mut App,
    tui: &mut tui::Tui,
    server: &mut AppServerSession,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    app.drain_active_thread_events(tui).await?;
    while let Ok(event) = events.try_recv() {
        Box::pin(app.handle_event(tui, server, event)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn late_compaction_summary_updates_the_original_owned_row_without_touching_the_new_turn()
-> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    app.chat_widget.local_settings.tui.show_compact_summary = true;
    let size = Size::new(/*width*/ 96, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    drain_end_to_end(&mut app, &mut tui, &mut server, &mut events).await?;

    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            thread_id.to_string(),
            TURN.to_string(),
            compaction(/*summary_pending*/ true, /*summary*/ None),
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 1,
        )),
    )
    .await?;
    let later_turn = "later-turn";
    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::TurnStarted(TurnStartedNotification {
            thread_id: thread_id.to_string(),
            turn: test_turn(later_turn, TurnStatus::InProgress, Vec::new()),
            agent_queue: None,
        }),
    )
    .await?;
    drain_end_to_end(&mut app, &mut tui, &mut server, &mut events).await?;
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::PlainHistoryCell::new(vec![LATER_ROW.into()])),
    );
    let frame = side_frame(&mut app, &mut tui, size)?;
    let pending = compaction_excerpt(&frame);
    assert!(frame.contains(LATER_ROW));
    insta::assert_snapshot!(pending, @"• Context compacted · local summary pending");

    let compaction_row = app
        .transcript_cells
        .iter()
        .find(|cell| cell.as_any().is::<history_cell::CompactionCell>())
        .expect("live compaction row");
    let native = compaction_row
        .scrollback_lines(size.width, HistoryRenderMode::Rich)
        .into_iter()
        .map(|line| line.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(native, @"• Context compacted");

    // Same item ID in another turn is not the original. The actual late result is idempotent.
    for (turn_id, summary) in [
        (later_turn, Some("Wrong turn")),
        (TURN, Some(SUMMARY)),
        (TURN, Some("Unexpected duplicate")),
    ] {
        app.enqueue_thread_notification(thread_id, settled_update(thread_id, turn_id, summary))
            .await?;
        drain_end_to_end(&mut app, &mut tui, &mut server, &mut events).await?;
    }
    let frame = side_frame(&mut app, &mut tui, size)?;
    assert_eq!(frame.matches("Context compacted").count(), 1);
    assert!(frame.contains(LATER_ROW));
    assert!(!frame.contains("Wrong turn") && !frame.contains("Unexpected duplicate"));
    insta::assert_snapshot!(compaction_excerpt(&frame), @"
    • Context compacted
      Continue with the remaining checks.
    ");
    assert_eq!(
        (
            app.chat_widget.last_turn_id(),
            app.chat_widget.is_agent_turn_running()
        ),
        (Some(later_turn), true),
    );
    Ok(())
}

#[test]
fn history_page_cannot_restore_pending_state_after_a_committed_summary() {
    let thread_id = ThreadId::new();
    let pending = compaction(/*summary_pending*/ true, /*summary*/ None);
    let mut turns = vec![test_turn(
        TURN,
        TurnStatus::Completed,
        vec![pending.clone()],
    )];
    let mut items = vec![
        (TURN.to_string(), pending.clone()),
        ("another-turn".into(), pending),
    ];
    let event =
        ThreadBufferedEvent::Notification(Box::new(settled_update(thread_id, TURN, Some(SUMMARY))));
    assert!(reconcile_history_page(
        &VecDeque::from([event]),
        &mut turns,
        &mut items,
    ));
    let settled = compaction(/*summary_pending*/ false, Some(SUMMARY));
    assert_eq!(
        (turns[0].item_payloads().cloned().collect::<Vec<_>>(), items),
        (
            vec![settled.clone()],
            vec![
                (TURN.to_string(), settled),
                (
                    "another-turn".into(),
                    compaction(/*summary_pending*/ true, /*summary*/ None)
                ),
            ],
        ),
    );
}

#[test]
fn replay_folds_the_late_result_into_the_hydrated_row_and_drops_its_mirrored_lifecycle() {
    let thread_id = ThreadId::new().to_string();
    let pending = compaction(/*summary_pending*/ true, /*summary*/ None);
    let mut store = ThreadEventStore::new(/*capacity*/ 3);
    store.set_turns(vec![test_turn(
        TURN,
        TurnStatus::Completed,
        vec![pending.clone()],
    )]);
    for notification in [
        ServerNotification::ItemStarted(ItemStartedNotification::new(
            thread_id.clone(),
            TURN.to_string(),
            pending.clone(),
            /*started_at_ms*/ 1,
        )),
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            thread_id.clone(),
            TURN.to_string(),
            pending,
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 2,
        )),
        settled_update(
            ThreadId::from_string(&thread_id).unwrap(),
            TURN,
            Some(SUMMARY),
        ),
    ] {
        // Buffer the notifications without preapplying them to the hydrated turn, as when a
        // stale attachment snapshot lands after the terminal summary notification.
        store.push_buffered_event(ThreadBufferedEvent::Notification(Box::new(notification)));
    }
    let mut snapshot = store.snapshot();
    reconcile_replay(&mut snapshot);
    assert_eq!(
        snapshot.turns[0]
            .item_payloads()
            .cloned()
            .collect::<Vec<_>>(),
        vec![compaction(/*summary_pending*/ false, Some(SUMMARY))],
    );
    assert!(matches!(
        snapshot.events.as_slice(),
        [ThreadBufferedEvent::Notification(notification)]
            if matches!(notification.as_ref(), ServerNotification::ContextCompactionSummaryUpdated(_))
    ));
}

#[test]
fn page_refresh_watermark_changes_when_a_buffered_summary_is_evicted() {
    let thread_id = ThreadId::new();
    let mut store = ThreadEventStore::new(/*capacity*/ 1);
    store.push_buffered_event(ThreadBufferedEvent::Notification(Box::new(settled_update(
        thread_id,
        TURN,
        Some(SUMMARY),
    ))));
    assert_eq!(store.compaction_summary_evictions, 0);
    store.push_buffered_event(ThreadBufferedEvent::Notification(Box::new(
        ServerNotification::TurnStarted(TurnStartedNotification {
            thread_id: thread_id.to_string(),
            turn: test_turn("later-turn", TurnStatus::InProgress, Vec::new()),
            agent_queue: None,
        }),
    )));
    assert_eq!(store.compaction_summary_evictions, 1);
}

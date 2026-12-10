#![cfg(test)]

use super::*;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::SubAgentCompletionModelVisibility;
use codex_protocol::protocol::sub_agent_completion_item_with_visibility;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

#[test]
fn buffered_answer_requires_a_paint_before_wheel_input() {
    let cwd = std::env::current_dir().unwrap();
    let mut pane = SideCompanion::empty(cwd);
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 20, /*height*/ 4,
    );
    pane.view
        .render(area, &mut Buffer::empty(area), &pane.cells);
    assert!(pane.can_scroll_without_refresh());

    let mut answer = SideAnswer::new(("turn".into(), "item".into()), /*index*/ 0);
    answer.pending = "new reply".into();
    pane.answer = Some(answer);
    assert!(!pane.can_scroll_without_refresh());

    pane.flush_answer();
    pane.view
        .render(area, &mut Buffer::empty(area), &pane.cells);
    assert!(pane.can_scroll_without_refresh());
}

#[tokio::test]
async fn parked_main_renders_completion_with_current_agent_metadata() -> color_eyre::Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let main = ThreadId::new();
    let worker = ThreadId::new();
    app.primary_thread_id = Some(main);
    app.active_thread_id = Some(worker);
    app.chat_widget.set_collab_agent_metadata(
        worker,
        Some("Kepler".into()),
        Some("explorer".into()),
    );
    let mut pane = SideCompanion::empty(app.config.cwd.to_path_buf());
    pane.display.last_completed_agent_message = Some(("main-turn".into(), "main-reply".into()));
    app.side_companions.insert(main, pane);

    let completion = sub_agent_completion_item_with_visibility(
        &worker.to_string(),
        &AgentStatus::Completed(Some("Found the issue.".into())),
        SubAgentCompletionModelVisibility::NotVisible,
    )
    .ok_or_else(|| color_eyre::eyre::eyre!("expected completion item"))?;
    app.enqueue_thread_notification(
        main,
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            main.to_string(),
            "main-turn".into(),
            ThreadItemPayload::from(TurnItem::AgentMessage(completion)),
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        )),
    )
    .await?;

    let rows = |pane: &SideCompanion| {
        pane.cells
            .iter()
            .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let pane = &app.side_companions[&main];
    insta::assert_snapshot!(rows(pane), @r"
    • Kepler [explorer] completed: (○ not visible)
      └ Found the issue.
    ");
    assert_eq!(
        pane.display.last_completed_agent_message,
        Some(("main-turn".into(), "main-reply".into()))
    );

    app.upsert_agent_picker_thread(
        worker,
        Some("Herschel".into()),
        Some("explorer".into()),
        /*is_closed*/ false,
    );
    app.refresh_collab_history();
    assert_eq!(
        rows(&app.side_companions[&main]),
        "• Herschel [explorer] completed: (○ not visible)\n  └ Found the issue."
    );
    assert_eq!(app.active_thread_id, Some(worker));
    Ok(())
}

use super::*;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStartedNotification;
use pretty_assertions::assert_eq;

fn turn(id: &str, status: TurnStatus) -> Turn {
    Turn {
        root_turn_id: None,
        id: id.into(),
        client_turn_id: None,
        items: Vec::new(),
        items_view: TurnItemsView::Full,
        status,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    }
}

#[test]
fn partial_snapshot_is_not_trusted_until_canonical_read_certifies_it() {
    let mut store = ThreadEventStore::new(/*capacity*/ 8);
    store.set_turns(vec![turn("retained", TurnStatus::Completed)]);
    assert_eq!(materialized_thread_turns(&store), None);
    store.turn_history_complete = true;
    assert_eq!(materialized_thread_turns(&store), Some(store.turns.clone()));
}

#[test]
fn lifecycle_materialization_and_eviction_preserve_the_authoritative_boundary() {
    let mut store = ThreadEventStore::new(/*capacity*/ 2);
    store.set_turns(vec![turn("first", TurnStatus::Completed)]);
    store.turn_history_complete = true;
    store.push_notification(ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread".into(),
        turn: turn("second", TurnStatus::InProgress),
        agent_queue: None,
    }));
    let completed = Turn {
        root_turn_id: Some("root-turn".into()),
        ..turn("second", TurnStatus::Completed)
    };
    store.push_notification(ServerNotification::TurnCompleted(
        TurnCompletedNotification {
            thread_id: "thread".into(),
            turn: completed.clone(),
        },
    ));
    assert_eq!(
        materialized_thread_turns(&store),
        Some(vec![turn("first", TurnStatus::Completed), completed,])
    );
    store.push_notification(ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread".into(),
        turn: turn("third", TurnStatus::InProgress),
        agent_queue: None,
    }));
    assert_eq!(materialized_thread_turns(&store), None);
}

#[test]
fn live_user_receipts_require_a_canonical_read_before_prompt_selection() {
    let mut store = ThreadEventStore::new(/*capacity*/ 8);
    store.set_turns(vec![turn("turn", TurnStatus::Completed)]);
    store.turn_history_complete = true;
    let receipt = ItemCompletedNotification::new(
        "thread".into(),
        "turn".into(),
        ThreadItemPayload::UserMessage {
            id: "live-uuid".into(),
            client_id: Some("submission".into()),
            content: Vec::new(),
        },
        /*started_at_ms*/ None,
        /*completed_at_ms*/ 0,
    );
    store.push_notification(ServerNotification::ItemCompleted(receipt));
    assert_eq!(materialized_thread_turns(&store), None);
}

//! Explicit-use ordering must remain authoritative for instant-input observers.

use super::*;
use crate::context::ContextualUserFragment;
use crate::context::McpServerUseInstructions;
use pretty_assertions::assert_eq;

#[test]
fn instant_input_detection_stops_at_the_explicit_activation_boundary() {
    let user = TurnInput::UserInput {
        metadata: UserInputMetadata {
            acceptance_order: Some(7),
            ..Default::default()
        },
        content: vec![ResolvedUserInput::Text {
            text: "the next user turn".to_string(),
            text_elements: Vec::new(),
        }],
        client_id: Some("client-next".to_string()),
    };
    let boundary = TurnInput::ResponseItem(ResponseItemEnvelope::new(
        ContextualUserFragment::into(McpServerUseInstructions::new(
            codex_mcp::McpServerKey::unscoped("docs"),
            "[]".to_string(),
        )),
    ));
    let mut queue = TurnInputQueue::default();
    queue.append_to_front(vec![boundary.clone().into(), user.clone().into()]);
    assert!(!queue.has_user_input());
    assert_eq!(
        queue.as_slice(),
        &[boundary.clone().into(), user.clone().into()]
    );

    // An earlier eligible input still interrupts. Removing it must not allow
    // the later input to leap over the retained explicit-use boundary.
    let before = TurnInput::UserInput {
        metadata: UserInputMetadata {
            acceptance_order: Some(6),
            ..Default::default()
        },
        content: vec![ResolvedUserInput::Text {
            text: "an earlier eligible input".to_string(),
            text_elements: Vec::new(),
        }],
        client_id: Some("client-before".to_string()),
    };
    queue.append_to_front(vec![before.clone().into()]);
    assert!(queue.has_user_input());
    let items = queue.take();
    assert_eq!(
        items,
        vec![before.into(), boundary.into(), user.clone().into()]
    );
    queue.append_to_front(items.into_iter().skip(/*n*/ 1).collect());
    assert!(!queue.has_user_input());

    // After the boundary has been consumed, the original input is eligible,
    // retaining its acceptance and client identities.
    let following = queue.take().into_iter().skip(/*n*/ 1).collect();
    queue.append_to_front(following);
    assert!(queue.has_user_input());
    assert_eq!(queue.as_slice(), &[user.into()]);
}

fn response_injection(activity: InputQueueActivity) -> TurnInput {
    let item = match activity {
        InputQueueActivity::Steer => ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![codex_protocol::models::input_text("injected")],
            phase: None,
            status: None,
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        },
        InputQueueActivity::Mailbox => ResponseItem::AgentMessage {
            id: None,
            author: "/root/worker".to_string(),
            recipient: "/root".to_string(),
            content: vec![
                codex_protocol::models::AgentMessageInputContent::InputText {
                    text: "native agent mail".to_string(),
                },
            ],
            internal_chat_message_metadata_passthrough: None,
        },
    };
    TurnInput::ResponseItem(ResponseItemEnvelope::new(item))
}

#[tokio::test]
async fn partial_boundary_drain_tracks_the_remaining_notifying_injection() {
    for (activity, injection_after_boundary) in [
        (InputQueueActivity::Steer, false),
        (InputQueueActivity::Steer, true),
        (InputQueueActivity::Mailbox, false),
        (InputQueueActivity::Mailbox, true),
    ] {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let state = Arc::clone(&active_turn.turn_state);
        let active = Mutex::new(Some(active_turn));
        let injection = response_injection(activity);
        let boundary = TurnInput::ResponseItem(ResponseItemEnvelope::new(
            ContextualUserFragment::into(McpServerUseInstructions::new(
                codex_mcp::McpServerKey::unscoped("docs"),
                "[]".to_string(),
            )),
        ));
        if injection_after_boundary {
            input_queue
                .extend_pending_input_for_turn_state(&state, vec![boundary.clone()])
                .await;
        }
        input_queue
            .extend_pending_input_and_notify_for_turn_state(&state, vec![injection.clone()])
            .await;
        if !injection_after_boundary {
            input_queue
                .extend_pending_input_for_turn_state(&state, vec![boundary.clone()])
                .await;
        }

        let drained = input_queue.get_pending_input(&active).await.0;
        assert_eq!(
            (
                drained,
                input_queue.subscribe_activity(Some(&state)).await.1,
                input_queue.take_pending_input_for_turn_state(&state).await,
            ),
            if injection_after_boundary {
                (
                    Vec::new(),
                    Some(activity),
                    vec![boundary.clone().into(), injection.into()],
                )
            } else {
                (vec![injection.into()], None, vec![boundary.clone().into()])
            },
        );
        input_queue
            .extend_pending_input_for_turn_state(&state, vec![boundary])
            .await;
        assert_eq!(input_queue.subscribe_activity(Some(&state)).await.1, None);
    }
}

#[tokio::test]
async fn partial_boundary_drain_preserves_the_remaining_notification_kind() {
    for (before_activity, after_activity) in [
        (InputQueueActivity::Steer, InputQueueActivity::Mailbox),
        (InputQueueActivity::Mailbox, InputQueueActivity::Steer),
    ] {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let state = Arc::clone(&active_turn.turn_state);
        let active = Mutex::new(Some(active_turn));
        let before = response_injection(before_activity);
        let after = response_injection(after_activity);
        let boundary = TurnInput::ResponseItem(ResponseItemEnvelope::new(
            ContextualUserFragment::into(McpServerUseInstructions::new(
                codex_mcp::McpServerKey::unscoped("docs"),
                "[]".to_string(),
            )),
        ));
        input_queue
            .extend_pending_input_and_notify_for_turn_state(&state, vec![before.clone()])
            .await;
        input_queue
            .extend_pending_input_for_turn_state(&state, vec![boundary.clone()])
            .await;
        input_queue
            .extend_pending_input_and_notify_for_turn_state(&state, vec![after.clone()])
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&state)).await.1,
            Some(InputQueueActivity::Steer)
        );

        assert_eq!(
            input_queue.get_pending_input(&active).await.0,
            vec![before.into()]
        );
        assert_eq!(
            input_queue.subscribe_activity(Some(&state)).await.1,
            Some(after_activity)
        );
        assert_eq!(
            input_queue.take_pending_input_for_turn_state(&state).await,
            vec![boundary.into(), after.into()]
        );
        assert_eq!(input_queue.subscribe_activity(Some(&state)).await.1, None);
    }
}

#[tokio::test]
async fn queued_passive_injected_mail_does_not_become_a_followup_trigger() {
    let queue = InputQueue::new();
    let mail = response_injection(InputQueueActivity::Mailbox);
    let context = TurnInput::ResponseItem(ResponseItemEnvelope::new(ContextualUserFragment::into(
        McpServerUseInstructions::new(codex_mcp::McpServerKey::unscoped("docs"), "[]".into()),
    )));
    queue
        .queue_turn_inputs(vec![context.clone(), mail.clone()])
        .await;
    assert!(!queue.has_queued_turn_trigger().await);
    assert_eq!(
        queue.queued_turn_inputs().await,
        vec![context.clone(), mail.clone()]
    );
    let user = TurnInput::UserInput {
        content: vec![ResolvedUserInput::Text {
            text: "new ordinary input".into(),
            text_elements: Vec::new(),
        }],
        client_id: None,
        metadata: Default::default(),
    };
    queue.queue_turn_inputs(vec![user.clone()]).await;
    assert!(queue.has_queued_turn_trigger().await);
    assert_eq!(
        queue.take_queued_turn_inputs().await,
        vec![context.into(), mail.into(), user.into()]
    );
    assert!(!queue.has_queued_turn_trigger().await);
}

#[test_case::test_case(false; "human_prompt")]
#[test_case::test_case(true; "attributed_prompt")]
#[tokio::test]
async fn prompt_wait_generation_preserves_deferred_mail_and_never_consumes_input(agent: bool) {
    let queue = InputQueue::new();
    let state = Mutex::new(TurnState::default());
    state
        .lock()
        .await
        .set_mailbox_delivery_phase(MailboxDeliveryPhase::NextTurn);
    let (mut prompt_activity, pending) = queue.subscribe_steer_activity(Some(&state)).await;
    assert!(!pending);
    let mail = response_injection(InputQueueActivity::Mailbox);
    queue
        .extend_pending_input_and_notify_for_turn_state(&state, vec![mail.clone()])
        .await;
    assert!(matches!(prompt_activity.has_changed(), Ok(false)));
    assert!(
        !state
            .lock()
            .await
            .accepts_mailbox_delivery_for_current_turn()
    );
    let content = vec![ResolvedUserInput::Text {
        text: "release the exact wait".into(),
        text_elements: Vec::new(),
    }];
    let prompt = if agent {
        TurnInput::AgentInput {
            context: Vec::new(),
            content,
            presentation: AgentInputPresentation::Attributed("receiver-bound task".into()),
            metadata: Default::default(),
        }
    } else {
        TurnInput::UserInput {
            content,
            client_id: Some("wait-input".into()),
            metadata: Default::default(),
        }
    };
    queue
        .extend_pending_input_and_notify_for_turn_state(&state, vec![prompt.clone()])
        .await;
    assert!(matches!(prompt_activity.has_changed(), Ok(true)));
    assert_eq!(*prompt_activity.borrow_and_update(), 1);
    assert!(
        state
            .lock()
            .await
            .accepts_mailbox_delivery_for_current_turn()
    );
    assert!(queue.subscribe_steer_activity(Some(&state)).await.1);
    assert_eq!(
        queue.take_pending_input_for_turn_state(&state).await,
        vec![InputQueueEntry::from(mail), InputQueueEntry::from(prompt)]
    );
    assert!(!queue.subscribe_steer_activity(Some(&state)).await.1);
}

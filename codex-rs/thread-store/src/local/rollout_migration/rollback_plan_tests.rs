use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserAgentControlAction;
use codex_protocol::items::UserAgentControlItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentResponseFinalDelivery;
use codex_protocol::protocol::AgentResponseObservation;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::PERSISTENT_AGENT_REPLY_ROUTE_CONTENT_KIND;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::protocol::UserMessageEvent;
use codex_protocol::protocol::new_user_agent_task_context_response_item_id;
use codex_rollout::CompactedItem;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use pretty_assertions::assert_eq;

use super::*;

#[test]
fn migration_respects_checkpoint_rollback_order() {
    for checkpoint_after_rollback in [true, false] {
        let replacement = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "latest checkpoint".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let checkpoint = line(RolloutItem::Compacted(Box::new(CompactedItem {
            message: "latest checkpoint".to_string(),
            replacement_history: Some(vec![replacement.clone().into()]),
            window_number: Some(2),
            ..Default::default()
        })));
        let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
            ThreadRolledBackEvent {
                num_turns: 1,
                materialized_turns: None,
                rollback_start_index: None,
            },
        )));
        let mut lines = vec![line(RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                message: "removed user turn".to_string(),
                ..Default::default()
            },
        )))];
        let checkpoint_index = if checkpoint_after_rollback {
            lines.extend([rollback, checkpoint]);
            2
        } else {
            lines.extend([checkpoint, rollback]);
            1
        };
        let plan = prepare_plan(&lines);
        let migrated = plan
            .apply(checkpoint_index, lines[checkpoint_index].clone())
            .expect("apply checkpoint plan")
            .expect("checkpoint remains canonical");
        let expected_history = if checkpoint_after_rollback {
            vec![replacement.into()]
        } else {
            Vec::new()
        };
        let RolloutItem::Compacted(mut expected) = lines[checkpoint_index].item.clone() else {
            unreachable!("fixture checkpoint")
        };
        expected.replacement_history = Some(expected_history);
        let RolloutItem::Compacted(migrated) = migrated.item else {
            panic!("migration must preserve the checkpoint record");
        };
        assert_eq!(migrated, expected);
    }
}

fn persistent_agent_reply_route() -> ResponseItem {
    let agent_id = ThreadId::new();
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: format!(
                "<agent_reply_route>\n{{\"agent_id\":\"{agent_id}\",\"send_input\":\"allowed_until_disabled\"}}\n</agent_reply_route>"
            ),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: Some(InternalChatMessageMetadataPassthrough {
            content_item_kinds: Some(vec![ContentItemKind(
                PERSISTENT_AGENT_REPLY_ROUTE_CONTENT_KIND.to_string(),
            )]),
            ..Default::default()
        }),
    }
}

#[test]
fn agent_observation_context_is_not_a_rollback_turn_boundary() {
    let response = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "<subagent_commentary>\ncommentary\n</subagent_commentary>".to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };

    assert!(!rollback::counts_as_boundary(&response.clone().into()));
    assert!(rollback::is_pre_turn_context_update(&response));
}

#[test]
fn persistent_agent_reply_route_survives_rollback_as_out_of_band_context() {
    let route = persistent_agent_reply_route();
    assert!(codex_history::persistent_agent_reply_route_source(&route.clone().into()).is_some());

    let kept_user = line(RolloutItem::ResponseItem(
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "kept question".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    ));
    let removed_user = line(RolloutItem::ResponseItem(
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "removed question".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    ));
    let route = line(RolloutItem::ResponseItem(route.into()));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let lines = [kept_user.clone(), removed_user, route.clone(), rollback];
    let mut planner = RollbackPlanner::new(HashMap::new());
    for line in &lines {
        planner.observe(line).expect("observe rollout line");
    }
    let plan = planner.finish();
    let retained = lines
        .into_iter()
        .enumerate()
        .filter_map(|(index, line)| plan.apply(index, line).expect("apply rollback plan"))
        .collect::<Vec<_>>();

    assert_eq!(
        serde_json::to_value(retained).expect("serialize retained rollout"),
        serde_json::to_value([kept_user, route]).expect("serialize expected rollout"),
    );
}

#[test]
fn persistent_agent_reply_route_survives_rewritten_compaction_checkpoint_once() {
    let route = persistent_agent_reply_route();
    let compaction = line(RolloutItem::Compacted(Box::new(CompactedItem {
        message: "checkpoint".to_string(),
        replacement_history: Some(vec![
            ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "removed question".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }
            .into(),
            route.clone().into(),
        ]),
        ..Default::default()
    })));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let lines = [compaction, rollback];
    let mut planner = RollbackPlanner::new(HashMap::new());
    for line in &lines {
        planner.observe(line).expect("observe rollout line");
    }
    let plan = planner.finish();
    let replacement_history = lines
        .into_iter()
        .enumerate()
        .filter_map(|(index, line)| plan.apply(index, line).expect("apply rollback plan"))
        .find_map(|line| match line.item {
            RolloutItem::Compacted(item) => item.replacement_history,
            _ => None,
        })
        .expect("retained compaction");

    assert_eq!(replacement_history, vec![route.into()]);
}

#[test]
fn user_agent_control_audit_survives_rollback_of_preceding_turn() {
    let thread_id = ThreadId::new();
    let user = line(RolloutItem::EventMsg(EventMsg::UserMessage(
        UserMessageEvent {
            message: "original turn".to_string(),
            ..Default::default()
        },
    )));
    let control = line(RolloutItem::EventMsg(EventMsg::ItemCompleted(
        ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: "user-control-1".to_string(),
            item: TurnItem::UserAgentControl(UserAgentControlItem::succeeded(
                UserAgentControlAction::Prompt,
            )),
            started_at_ms: Some(1),
            completed_at_ms: 1,
        },
    )));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let lines = [user, control, rollback];
    let plan = prepare_plan(&lines);

    assert!(
        plan.apply(0, lines[0].clone())
            .expect("apply user")
            .is_none()
    );
    assert!(
        plan.apply(1, lines[1].clone())
            .expect("apply control")
            .is_some()
    );
    assert!(
        plan.apply(2, lines[2].clone())
            .expect("apply rollback marker")
            .is_none()
    );
}

#[test]
fn user_agent_task_context_survives_rollback_of_surrounding_turn() {
    let user = line(RolloutItem::EventMsg(EventMsg::UserMessage(
        UserMessageEvent {
            message: "original turn".to_string(),
            ..Default::default()
        },
    )));
    let task = line(RolloutItem::ResponseItem(
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: Some(new_user_agent_task_context_response_item_id()),
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "<user_agent_task>delegated task</user_agent_task>".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    ));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let RolloutItem::ResponseItem(task_item) = &task.item else {
        unreachable!()
    };
    let observation = line(RolloutItem::AgentResponseObservation(
        AgentResponseObservation {
            observer_thread_id: ThreadId::new(),
            target_thread_id: ThreadId::new(),
            target_turn_id: Some("target-turn".to_string()),
            task_preview: None,
            promoted_task_context:
                codex_protocol::protocol::AgentResponsePromotedTaskContext::from_response_item(
                    &task_item.item,
                ),
            pending_commentary: false,
            commentary_after_sequences: Vec::new(),
            commentary_admissions: Vec::new(),
            commentary_delivery: None,
            target_messages: false,
            reply_route_enabled: None,
            reply_route_context_installed: false,
            queue_delivery: false,
            message_wake_turn_id: None,
            baseline_final_delivery: AgentResponseFinalDelivery::Passive,
            final_delivery: AgentResponseFinalDelivery::Wake,
            mailbox_final_subscription_message_id: None,
            mailbox_final_subscription_suppressed_message_id: None,
            final_delivery_response_item_id: None,
            committed_delivery_response_item_ids: Vec::new(),
        },
    ));
    let metadata = line(RolloutItem::InterAgentCommunicationMetadata {
        trigger_turn: false,
    });
    let lines = [
        user.clone(),
        metadata.clone(),
        task.clone(),
        observation.clone(),
        rollback.clone(),
    ];
    let plan = prepare_plan(&lines);

    assert!(
        plan.apply(0, lines[0].clone())
            .expect("apply user")
            .is_none()
    );
    assert!(
        plan.apply(2, lines[2].clone())
            .expect("apply task")
            .is_some()
    );
    assert!(
        plan.apply(4, lines[4].clone())
            .expect("apply rollback marker")
            .is_none()
    );
    let late = [user, metadata, task, rollback, observation];
    let plan = prepare_plan(&late);
    assert!(plan.apply(2, late[2].clone()).unwrap().is_none());
    assert!(plan.apply(4, late[4].clone()).unwrap().is_some());
}

#[test]
fn agent_response_observation_survives_rollback_of_surrounding_turn() {
    let user = line(RolloutItem::EventMsg(EventMsg::UserMessage(
        UserMessageEvent {
            message: "original turn".to_string(),
            ..Default::default()
        },
    )));
    let observation = line(RolloutItem::AgentResponseObservation(
        AgentResponseObservation {
            observer_thread_id: ThreadId::new(),
            target_thread_id: ThreadId::new(),
            target_turn_id: Some("target-turn".to_string()),
            task_preview: Some("review the change".to_string()),
            promoted_task_context: None,
            pending_commentary: true,
            commentary_after_sequences: vec![7],
            commentary_admissions: Vec::new(),
            commentary_delivery: None,
            target_messages: false,
            reply_route_enabled: None,
            reply_route_context_installed: false,
            queue_delivery: false,
            message_wake_turn_id: None,
            baseline_final_delivery: AgentResponseFinalDelivery::Passive,
            final_delivery: AgentResponseFinalDelivery::Wake,
            final_delivery_response_item_id: None,
            committed_delivery_response_item_ids: Vec::new(),
            mailbox_final_subscription_message_id: None,
            mailbox_final_subscription_suppressed_message_id: None,
        },
    ));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let lines = [user, observation, rollback];
    let plan = prepare_plan(&lines);

    assert!(
        plan.apply(0, lines[0].clone())
            .expect("apply user")
            .is_none()
    );
    assert!(
        plan.apply(1, lines[1].clone())
            .expect("apply observation")
            .is_some()
    );
    assert!(
        plan.apply(2, lines[2].clone())
            .expect("apply rollback marker")
            .is_none()
    );
}

#[test]
fn committed_agent_response_pair_survives_historical_rollback() {
    let response_item_id = ResponseItemId::with_suffix("amsg", "committed");
    let user = line(RolloutItem::EventMsg(EventMsg::UserMessage(
        UserMessageEvent {
            message: "original turn".to_string(),
            ..Default::default()
        },
    )));
    let metadata = line(RolloutItem::InterAgentCommunicationMetadata { trigger_turn: true });
    let response = line(RolloutItem::ResponseItem(
        ResponseItem::AgentMessage {
            id: Some(response_item_id.clone()),
            author: "/root/worker".to_string(),
            recipient: "/root".to_string(),
            content: vec![AgentMessageInputContent::InputText {
                text: "committed response".to_string(),
            }],
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    ));
    let observation = line(RolloutItem::AgentResponseObservation(
        AgentResponseObservation {
            observer_thread_id: ThreadId::new(),
            target_thread_id: ThreadId::new(),
            target_turn_id: Some("target-turn".to_string()),
            task_preview: None,
            promoted_task_context: None,
            pending_commentary: false,
            commentary_after_sequences: Vec::new(),
            commentary_admissions: Vec::new(),
            commentary_delivery: None,
            target_messages: false,
            reply_route_enabled: None,
            reply_route_context_installed: false,
            queue_delivery: false,
            message_wake_turn_id: None,
            baseline_final_delivery: AgentResponseFinalDelivery::Passive,
            final_delivery: AgentResponseFinalDelivery::Wake,
            final_delivery_response_item_id: Some(response_item_id.clone()),
            committed_delivery_response_item_ids: vec![response_item_id],
            mailbox_final_subscription_message_id: None,
            mailbox_final_subscription_suppressed_message_id: None,
        },
    ));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let lines = [
        user.clone(),
        metadata.clone(),
        response.clone(),
        observation.clone(),
        rollback,
    ];
    let plan = prepare_plan(&lines);
    let retained = lines
        .into_iter()
        .enumerate()
        .filter_map(|(index, line)| plan.apply(index, line).expect("apply rollback plan"))
        .collect::<Vec<_>>();

    assert_eq!(
        serde_json::to_value(retained).expect("serialize retained rollout"),
        serde_json::to_value([user, metadata, response, observation])
            .expect("serialize expected rollout"),
    );
}

#[test]
fn adjacent_observation_preserves_committed_response_in_rewritten_compaction() {
    let response_item_id = ResponseItemId::with_suffix("amsg", "late-commit");
    let committed_response = ResponseItem::AgentMessage {
        id: Some(response_item_id.clone()),
        author: "/root/worker".to_string(),
        recipient: "/root".to_string(),
        content: vec![AgentMessageInputContent::InputText {
            text: "committed response".to_string(),
        }],
        internal_chat_message_metadata_passthrough: None,
    };
    let metadata = line(RolloutItem::InterAgentCommunicationMetadata { trigger_turn: true });
    let response = line(RolloutItem::ResponseItem(committed_response.clone().into()));
    let compaction = line(RolloutItem::Compacted(Box::new(CompactedItem {
        message: "checkpoint".to_string(),
        replacement_history: Some(vec![
            ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "remove question".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }
            .into(),
            committed_response.clone().into(),
        ]),
        ..Default::default()
    })));
    let rollback = line(RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
        ThreadRolledBackEvent {
            num_turns: 1,
            materialized_turns: Some(1),
            rollback_start_index: None,
        },
    )));
    let observation = line(RolloutItem::AgentResponseObservation(
        AgentResponseObservation {
            observer_thread_id: ThreadId::new(),
            target_thread_id: ThreadId::new(),
            target_turn_id: Some("target-turn".to_string()),
            task_preview: None,
            promoted_task_context: None,
            pending_commentary: false,
            commentary_after_sequences: Vec::new(),
            commentary_admissions: Vec::new(),
            commentary_delivery: None,
            target_messages: false,
            reply_route_enabled: None,
            reply_route_context_installed: false,
            queue_delivery: false,
            message_wake_turn_id: None,
            baseline_final_delivery: AgentResponseFinalDelivery::Passive,
            final_delivery: AgentResponseFinalDelivery::Wake,
            final_delivery_response_item_id: Some(response_item_id.clone()),
            committed_delivery_response_item_ids: vec![response_item_id],
            mailbox_final_subscription_message_id: None,
            mailbox_final_subscription_suppressed_message_id: None,
        },
    ));
    let lines = [metadata, response, observation, compaction, rollback];
    let plan = prepare_plan(&lines);
    let replacement_history = lines
        .into_iter()
        .enumerate()
        .filter_map(|(index, line)| plan.apply(index, line).expect("apply rollback plan"))
        .find_map(|line| match line.item {
            RolloutItem::Compacted(item) => item.replacement_history,
            _ => None,
        })
        .expect("retained compaction");

    assert_eq!(replacement_history, vec![committed_response.into()]);
}

fn line(item: RolloutItem) -> RolloutLine {
    RolloutLine {
        timestamp: "2026-08-12T00:00:00Z".to_string(),
        ordinal: None,
        item,
    }
}

fn prepare_plan(lines: &[RolloutLine]) -> RollbackPlan {
    let mut provenance = super::super::context_provenance::ContextProvenance::default();
    for line in lines {
        provenance.observe(&line.item);
    }
    let mut planner = RollbackPlanner::new(provenance.finish());
    for line in lines {
        planner.observe(line).expect("observe rollout line");
    }
    planner.finish()
}

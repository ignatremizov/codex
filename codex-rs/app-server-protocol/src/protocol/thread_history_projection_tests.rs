use codex_history::RolloutEventMetadata;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserAgentControlAction;
use codex_protocol::items::UserAgentControlItem;
use codex_protocol::items::UserAgentControlStatus;
use codex_protocol::items::UserAgentInputOutcome;
use codex_protocol::items::UserMessageItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentResponseFinalDelivery;
use codex_protocol::protocol::AgentResponseObservation;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::security_risk::SecurityRiskScore;
use codex_protocol::user_input::UserInput;
use codex_rollout::CompactedItem;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use codex_utils_absolute_path::test_support::PathBufExt;
use codex_utils_absolute_path::test_support::test_path_buf;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::time::Duration;

use super::*;
use crate::build_turns_from_rollout_items;
use crate::protocol::v2::ThreadItemPayload;
use crate::protocol::v2::TurnError;

#[test]
fn projects_completed_compaction_payload_and_timestamps() {
    let item = TurnItem::ContextCompaction(ContextCompactionItem {
        id: "compaction-1".to_string(),
        summary_pending: false,
        summary: Some("summary".to_string()),
        message: Some("full compacted prompt".to_string()),
        decode_error: Some("decoder failed".to_string()),
        available_skills: vec!["test-tui".to_string()],
    });
    assert_eq!(
        project(item_completed(ThreadId::new(), "turn-1", item)),
        ThreadHistoryChangeSet {
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "turn-1".to_string(),
                item: ThreadItem {
                    payload: ThreadItemPayload::ContextCompaction {
                        id: "compaction-1".to_string(),
                        summary_pending: false,
                        summary: Some("summary".to_string()),
                        message: Some("full compacted prompt".to_string()),
                        decode_error: Some("decoder failed".to_string()),
                        available_skills: vec!["test-tui".to_string()],
                    },
                    started_at_ms: Some(100),
                    completed_at_ms: Some(123),
                },
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_turn_lifecycle_without_prior_builder_state() {
    let client_turn_id = "caller:history-turn/01";
    let project_started = |client_turn_id| {
        project(RolloutItem::EventMsg(EventMsg::TurnStarted(
            TurnStartedEvent {
                turn_attribution: None,
                agent_queue: None,
                turn_id: "turn-1".to_string(),
                client_turn_id,
                root_turn_id: Some("root-turn".into()),
                trace_id: None,
                started_at: Some(10),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            },
        )))
    };
    let completed = project(RolloutItem::EventMsg(EventMsg::TurnComplete(
        TurnCompleteEvent {
            root_turn_id: Some("root-turn".into()),
            turn_id: "turn-1".to_string(),
            client_turn_id: Some(client_turn_id.into()),
            last_agent_message: None,
            error: None,
            started_at: Some(10),
            completed_at: Some(20),
            duration_ms: Some(10_000),
            time_to_first_token_ms: None,
        },
    )));

    let mut started = ThreadHistoryChangeSet {
        changed_turns: vec![ThreadHistoryTurnMetadata {
            turn_id: "turn-1".into(),
            root_turn_id: Some("root-turn".into()),
            client_turn_id: None,
            status: TurnStatus::InProgress,
            error: None,
            started_at: Some(10),
            completed_at: None,
            duration_ms: None,
        }],
        ..Default::default()
    };
    assert_eq!(project_started(None), started);
    started.changed_turns[0].client_turn_id = Some(client_turn_id.into());
    assert_eq!(project_started(Some(client_turn_id.into())), started);
    assert_eq!(
        completed,
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "turn-1".to_string(),
                root_turn_id: Some("root-turn".into()),
                client_turn_id: Some(client_turn_id.into()),
                status: TurnStatus::Completed,
                error: None,
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_failed_turn_completion_as_snapshot() {
    let error = ErrorEvent {
        misalignment: None,
        message: "request failed".to_string(),
        codex_error_info: None,
    };

    let changes = project(RolloutItem::EventMsg {
        event: EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id: "turn-1".to_string(),
            client_turn_id: None,
            last_agent_message: None,
            error: Some(error),
            started_at: Some(10),
            completed_at: Some(20),
            duration_ms: Some(10_000),
            time_to_first_token_ms: None,
        }),
        metadata: Some(RolloutEventMetadata {
            rejected_audio_file_ids: vec!["file_rejected".into()],
        }),
    });

    assert_eq!(
        changes,
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "turn-1".to_string(),
                root_turn_id: None,
                client_turn_id: None,
                status: TurnStatus::Failed,
                error: Some(TurnError {
                    misalignment: None,
                    message: "request failed".to_string(),
                    codex_error_info: None,
                    additional_details: None,
                }),
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_completed_canonical_turn_items() {
    let thread_id = ThreadId::default();
    let user_item = TurnItem::UserMessage(UserMessageItem {
        id: "user-1".to_string(),
        client_id: None,
        content: vec![UserInput::Text {
            text: "hello".to_string(),
            text_elements: Vec::new(),
        }],
    });
    let agent_item = TurnItem::AgentMessage(AgentMessageItem {
        moderation: None,
        id: "agent-1".to_string(),
        content: vec![AgentMessageContent::Text {
            text: "done".to_string(),
        }],
        phase: None,
        memory_citation: None,
        delivery: None,
        questions: None,
        attribution: None,
        input: None,
        sub_agent_completion: None,
    });

    let user_changes = project(item_completed(thread_id, "turn-1", user_item.clone()));
    let agent_changes = project(item_completed(thread_id, "turn-1", agent_item.clone()));

    assert_eq!(
        user_changes.changed_items,
        vec![ThreadHistoryItemChange {
            turn_id: "turn-1".to_string(),
            item: ThreadItem {
                payload: ThreadItemPayload::from(user_item),
                started_at_ms: Some(100),
                completed_at_ms: Some(123)
            }
        }]
    );
    assert_eq!(
        agent_changes.changed_items,
        vec![ThreadHistoryItemChange {
            turn_id: "turn-1".to_string(),
            item: ThreadItem {
                payload: ThreadItemPayload::from(agent_item),
                started_at_ms: Some(100),
                completed_at_ms: Some(123)
            }
        }]
    );
}

#[test]
fn projects_optional_completed_item_lifecycle_timestamps() {
    let item = TurnItem::UserMessage(UserMessageItem {
        id: "user-1".to_string(),
        client_id: None,
        content: Vec::new(),
    });

    for (started_at_ms, completed_at_ms, expected_completed_at_ms) in
        [(None, 123, Some(123)), (Some(100), 0, None)]
    {
        let changes = project(RolloutItem::EventMsg(EventMsg::ItemCompleted(
            ItemCompletedEvent {
                content_token_count: None,
                thread_id: ThreadId::default(),
                turn_id: "turn-1".to_string(),
                item: item.clone(),
                started_at_ms,
                completed_at_ms,
            },
        )));

        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "turn-1".to_string(),
                    item: ThreadItem {
                        payload: ThreadItemPayload::from(item.clone()),
                        started_at_ms,
                        completed_at_ms: expected_completed_at_ms
                    }
                }],
                ..Default::default()
            }
        );
    }
}

#[test]
fn peer_message_audit_replays_without_completing_active_root_turn() {
    let root = ThreadId::new();
    let sender = ThreadId::new();
    let recipient = ThreadId::new();
    let mut message = AgentMessageItem::new(&[AgentMessageContent::Text {
        text: format!("Agent message from `{sender}` to `{recipient}`:\n\nUse the new API."),
    }]);
    message.id =
        codex_protocol::protocol::new_attributed_agent_message_response_item_id().to_string();
    message.phase = Some(MessagePhase::Commentary);
    let expected = ThreadItem {
        payload: ThreadItemPayload::from(TurnItem::AgentMessage(message.clone())),
        started_at_ms: Some(100),
        completed_at_ms: Some(123),
    };

    for turn_id in [message.id.as_str(), "active-root-turn"] {
        let event = item_completed(root, turn_id, TurnItem::AgentMessage(message.clone()));
        assert_eq!(
            project(event.clone()).changed_items,
            vec![ThreadHistoryItemChange {
                turn_id: turn_id.to_string(),
                item: expected.clone(),
            }]
        );
        let mut builder = crate::ThreadHistoryBuilder::new();
        if turn_id == "active-root-turn" {
            builder.handle_event(&EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                client_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
                agent_queue: None,
                root_turn_id: None,
            }));
            builder.handle_rollout_item(&event);
            let active = builder
                .active_turn_snapshot()
                .expect("Main is still active");
            assert_eq!(
                (active.id, active.status, active.items),
                (
                    turn_id.to_string(),
                    TurnStatus::InProgress,
                    vec![expected.clone()]
                )
            );
        } else {
            let turns = build_turns_from_rollout_items(&[event]);
            assert_eq!(turns.len(), 1);
            assert_eq!(&turns[0].items, &vec![expected.clone()]);
        }
    }
}

#[test]
fn projects_user_agent_control_as_a_completed_standalone_turn() {
    let target_thread_id = ThreadId::new();
    let expected_target_thread_id = target_thread_id.to_string();
    let item = TurnItem::UserAgentControl(UserAgentControlItem {
        id: "control-1".to_string(),
        action: UserAgentControlAction::Prompt,
        authored_selector: Some("2".to_string()),
        target_thread_id: Some(target_thread_id),
        observer_thread_id: None,
        authored_observer_selector: None,
        reply_recipient_thread_id: None,
        previous_owner_session_id: None,
        new_owner_session_id: None,
        agent_ref: Some(2),
        nickname: Some("Anscombe".to_string()),
        task_path: None,
        task: None,
        task_path_mapping: Vec::new(),
        role: Some("reviewer".to_string()),
        model: None,
        reasoning_effort: None,
        prompt_preview: Some("Review the latest diff.".to_string()),
        resumed_target: false,
        fork_mode: None,
        observe_commentary: Some(true),
        final_response: Some(AgentResponseFinalDelivery::Wake),
        target_messages: Some(false),
        queue_input: Some(false),
        input_outcome: Some(UserAgentInputOutcome::Admitted),
        status: UserAgentControlStatus::Succeeded,
        error: None,
    });

    assert_eq!(
        project(item_completed(
            ThreadId::default(),
            "control-1",
            item.clone()
        )),
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "control-1".to_string(),
                root_turn_id: None,
                client_turn_id: None,
                status: TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            }],
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "control-1".to_string(),
                item: ThreadItem {
                    payload: ThreadItemPayload::from(item.clone()),
                    started_at_ms: Some(100),
                    completed_at_ms: Some(123),
                },
            }],
            ..Default::default()
        }
    );
    let ThreadItemPayload::UserAgentControl {
        target_thread_id,
        agent_ref,
        action,
        input_outcome,
        status,
        ..
    } = ThreadItemPayload::from(item)
    else {
        panic!("user agent control item projected to an unexpected wire variant");
    };
    assert_eq!(target_thread_id, Some(expected_target_thread_id));
    assert_eq!(agent_ref, Some("2".to_string()));
    assert_eq!(action, crate::protocol::v2::UserAgentControlAction::Prompt);
    assert_eq!(
        input_outcome,
        Some(crate::protocol::v2::AgentInputOutcome::Admitted)
    );
    assert_eq!(
        status,
        crate::protocol::v2::UserAgentControlStatus::Succeeded
    );
}

#[test]
fn projects_detached_user_shell_as_a_completed_standalone_turn() {
    let item = TurnItem::CommandExecution(CommandExecutionItem {
        model_context: None,
        sandbox_type: None,
        id: "shell-turn".to_string(),
        deadline_at_ms: None,
        plugin_id: None,
        script_path: None,
        process_id: Some("12345".to_string()),
        command: vec!["sleep".to_string(), "60".to_string()],
        cwd: test_path_buf("/tmp").abs().into(),
        parsed_cmd: Vec::new(),
        source: ExecCommandSource::UserShell,
        user_shell_response_handling: None,
        interaction_input: None,
        status: CommandExecutionStatus::Completed,
        aggregated_output: Some(String::new()),
        exit_code: Some(0),
        duration: Some(Duration::from_secs(1)),
    });

    assert_eq!(
        project(item_completed(
            ThreadId::default(),
            "shell-turn",
            item.clone()
        )),
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "shell-turn".to_string(),
                root_turn_id: None,
                client_turn_id: None,
                status: TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            }],
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "shell-turn".to_string(),
                item: ThreadItem {
                    payload: ThreadItemPayload::from(item.clone()),
                    started_at_ms: Some(100),
                    completed_at_ms: Some(123),
                },
            }],
            ..Default::default()
        }
    );

    let mut active_turn_item = item;
    let TurnItem::CommandExecution(command) = &mut active_turn_item else {
        unreachable!();
    };
    command.id = "shell-call".to_string();
    assert_eq!(
        project(item_completed(
            ThreadId::default(),
            "active-turn",
            active_turn_item.clone()
        )),
        ThreadHistoryChangeSet {
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "active-turn".to_string(),
                item: ThreadItem {
                    payload: ThreadItemPayload::from(active_turn_item),
                    started_at_ms: Some(100),
                    completed_at_ms: Some(123),
                },
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_user_agent_control_inside_an_active_turn_without_completing_it() {
    let item = TurnItem::UserAgentControl(UserAgentControlItem::succeeded(
        UserAgentControlAction::Prompt,
    ));

    assert_eq!(
        project(item_completed(
            ThreadId::default(),
            "active-turn",
            item.clone()
        )),
        ThreadHistoryChangeSet {
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "active-turn".to_string(),
                item: ThreadItem {
                    payload: ThreadItemPayload::from(item),
                    started_at_ms: Some(100),
                    completed_at_ms: Some(123),
                },
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_inter_agent_response_items_into_paginated_history() {
    let mut item = ResponseItem::AgentMessage {
        id: Some(ResponseItemId::with_suffix("amsg", "task")),
        author: "/root".to_string(),
        recipient: "/root/worker".to_string(),
        content: vec![AgentMessageInputContent::InputText {
            text: "Inspect the repository.".to_string(),
        }],
        internal_chat_message_metadata_passthrough: None,
    };
    item.set_turn_id_if_missing("turn-1");

    assert_eq!(
        project(RolloutItem::ResponseItem(item.into())),
        ThreadHistoryChangeSet {
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "turn-1".to_string(),
                item: ThreadItem::untimed(ThreadItemPayload::AgentMessage {
                    moderation: None,
                    id: "amsg_task".to_string(),
                    text: "Agent message from `/root`:\n\nInspect the repository.".to_string(),
                    inter_agent_source: Some(crate::protocol::v2::InterAgentMessageSource {
                        author: "/root".to_string(),
                        recipient: "/root/worker".to_string(),
                    }),
                    attribution: None,
                    input: None,
                    phase: Some(MessagePhase::Commentary),
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                }),
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_legacy_inter_agent_communication_into_paginated_history() {
    let mut communication = codex_protocol::protocol::InterAgentCommunication::new(
        codex_protocol::AgentPath::root(),
        codex_protocol::AgentPath::root()
            .join("worker")
            .expect("valid child"),
        Vec::new(),
        "legacy".to_string(),
        /*trigger_turn*/ false,
    );
    communication.id = Some(ResponseItemId::with_suffix("amsg", "legacy"));
    communication.set_turn_id_if_missing("turn-legacy");
    assert_eq!(
        project(RolloutItem::InterAgentCommunication(communication)),
        ThreadHistoryChangeSet {
            changed_items: vec![ThreadHistoryItemChange {
                turn_id: "turn-legacy".to_string(),
                item: ThreadItem::untimed(ThreadItemPayload::AgentMessage {
                    moderation: None,
                    id: "amsg_legacy".to_string(),
                    text: "Agent message from `/root`:\n\nlegacy".to_string(),
                    inter_agent_source: Some(crate::protocol::v2::InterAgentMessageSource {
                        author: "/root".to_string(),
                        recipient: "/root/worker".to_string(),
                    }),
                    phase: Some(MessagePhase::Commentary),
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                    attribution: None,
                    input: None,
                }),
            }],
            ..Default::default()
        }
    );
}

#[test]
fn ignores_legacy_abort_without_turn_id_and_context_only_records() {
    let aborted = project(RolloutItem::EventMsg(EventMsg::TurnAborted(
        TurnAbortedEvent {
            root_turn_id: None,
            turn_id: None,
            client_turn_id: None,
            reason: TurnAbortReason::Interrupted,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        },
    )));
    let compacted = project(RolloutItem::Compacted(Box::new(CompactedItem {
        message: String::new(),
        replacement_history: None,
        retained_context: None,
        guardian_history: None,
        mcp_resource_origins: None,
        compaction_summary_tokens: None,
        window_number: None,
        first_window_id: None,
        previous_window_id: None,
        window_id: None,
        compaction_response_id: None,
        latest_token_usage_record: None,
        resume_metadata: None,
        ..Default::default()
    })));
    let security_risk = project(RolloutItem::SecurityRiskScore(SecurityRiskScore {
        scores: BTreeMap::from([("action_risk".to_string(), 0.92)]),
        call_id: None,
        action: None,
        sampled_at: None,
    }));
    let response_observation = project(RolloutItem::AgentResponseObservation(
        AgentResponseObservation {
            observer_thread_id: ThreadId::new(),
            target_thread_id: ThreadId::new(),
            target_turn_id: Some("target-turn".to_string()),
            task_preview: None,
            promoted_task_context: None,
            target_messages: false,
            queue_delivery: false,
            message_wake_turn_id: None,
            pending_commentary: true,
            commentary_after_sequences: vec![0],
            commentary_admissions: Vec::new(),
            commentary_delivery: None,
            reply_route_enabled: None,
            reply_route_context_installed: false,
            baseline_final_delivery: AgentResponseFinalDelivery::Passive,
            final_delivery: AgentResponseFinalDelivery::Wake,
            final_delivery_response_item_id: None,
            committed_delivery_response_item_ids: Vec::new(),
            mailbox_final_subscription_message_id: None,
            mailbox_final_subscription_suppressed_message_id: None,
        },
    ));

    assert!(aborted.is_empty());
    assert!(compacted.is_empty());
    assert!(security_risk.is_empty());
    assert!(response_observation.is_empty());
}

#[test]
fn ignores_representation_only_compaction_repairs() {
    let repair = RolloutItem::Compacted(Box::new(CompactedItem {
        replacement_history_media_repair: true,
        ..Default::default()
    }));
    let turns = build_turns_from_rollout_items(std::slice::from_ref(&repair));

    assert!(turns.is_empty());
    let semantic = RolloutItem::Compacted(Box::default());
    let expected = build_turns_from_rollout_items(std::slice::from_ref(&semantic));
    assert_eq!(expected.len(), 1, "a real compaction still owns a turn");
    assert_eq!(
        build_turns_from_rollout_items(&[semantic, repair]),
        expected,
        "a repair cannot create or alter semantic compaction history"
    );
}

#[test]
fn projects_identified_turn_aborts() {
    let client_turn_id = "caller:interrupted-turn/01";
    let changes = project(RolloutItem::EventMsg(EventMsg::TurnAborted(
        TurnAbortedEvent {
            root_turn_id: Some("root-turn".into()),
            turn_id: Some("turn-1".to_string()),
            client_turn_id: Some(client_turn_id.into()),
            reason: TurnAbortReason::Interrupted,
            error: None,
            started_at: Some(10),
            completed_at: Some(20),
            duration_ms: Some(10_000),
        },
    )));

    assert_eq!(
        changes,
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "turn-1".to_string(),
                root_turn_id: Some("root-turn".into()),
                client_turn_id: Some(client_turn_id.into()),
                status: TurnStatus::Interrupted,
                error: None,
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }],
            ..Default::default()
        }
    );
}

fn project(item: RolloutItem) -> ThreadHistoryChangeSet {
    project_rollout_line(&RolloutLine {
        timestamp: "2026-07-09T00:00:00.000Z".to_string(),
        ordinal: Some(7),
        item,
    })
}

fn item_completed(thread_id: ThreadId, turn_id: &str, item: TurnItem) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id,
        turn_id: turn_id.to_string(),
        item,
        started_at_ms: Some(100),
        completed_at_ms: 123,
    }))
}

use crate::protocol::common::ServerNotification;
use crate::protocol::item_builders::build_command_execution_begin_item;
use crate::protocol::item_builders::build_command_execution_end_item;
use crate::protocol::item_builders::convert_patch_changes;
use crate::protocol::v2::AgentMessageDeltaNotification;
use crate::protocol::v2::CollabAgentRef;
use crate::protocol::v2::CollabAgentState;
use crate::protocol::v2::CollabAgentTool;
use crate::protocol::v2::CollabAgentToolCallStatus;
use crate::protocol::v2::CommandExecutionOutputDeltaNotification;
use crate::protocol::v2::ContextCompactionStatusNotification;
use crate::protocol::v2::ContextCompactionSummaryUpdatedNotification;
use crate::protocol::v2::DynamicToolCallOutputContentItem;
use crate::protocol::v2::DynamicToolCallStatus;
use crate::protocol::v2::FileChangePatchUpdatedNotification;
use crate::protocol::v2::ItemCompletedNotification;
use crate::protocol::v2::ItemStartedNotification;
use crate::protocol::v2::PlanDeltaNotification;
use crate::protocol::v2::ReasoningSummaryPartAddedNotification;
use crate::protocol::v2::ReasoningSummaryTextDeltaNotification;
use crate::protocol::v2::ReasoningTextDeltaNotification;
use crate::protocol::v2::TerminalInteractionNotification;
use crate::protocol::v2::TerminalWait;
use crate::protocol::v2::TerminalWaitCompletionReason;
use crate::protocol::v2::TerminalWaitMode;
use crate::protocol::v2::ThreadItem;
use crate::protocol::v2::ThreadItemPayload;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem as CoreDynamicToolCallOutputContentItem;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use std::collections::HashMap;

/// Build the v2 app-server notification that directly corresponds to a single core event.
///
/// This only covers the stateless event-to-notification projections that have a one-to-one
/// mapping. Callers remain responsible for any surrounding state checks or side effects before
/// invoking this helper.
pub fn item_event_to_server_notification(
    msg: EventMsg,
    thread_id: &str,
    turn_id: &str,
) -> ServerNotification {
    let thread_id = thread_id.to_string();
    let turn_id = turn_id.to_string();
    match msg {
        EventMsg::DynamicToolCallResponse(response) => {
            let status = if response.success {
                DynamicToolCallStatus::Completed
            } else {
                DynamicToolCallStatus::Failed
            };
            let duration_ms = i64::try_from(response.duration.as_millis()).ok();
            let item = ThreadItemPayload::DynamicToolCall {
                id: response.call_id,
                namespace: response.namespace,
                tool: response.tool,
                arguments: response.arguments,
                status,
                content_items: Some(
                    response
                        .content_items
                        .into_iter()
                        .map(|item| match item {
                            CoreDynamicToolCallOutputContentItem::InputText { text } => {
                                DynamicToolCallOutputContentItem::InputText { text }
                            }
                            CoreDynamicToolCallOutputContentItem::InputImage { image_url } => {
                                DynamicToolCallOutputContentItem::InputImage { image_url }
                            }
                            CoreDynamicToolCallOutputContentItem::InputAudio { audio_url } => {
                                DynamicToolCallOutputContentItem::InputAudio { audio_url }
                            }
                        })
                        .collect(),
                ),
                success: Some(response.success),
                duration_ms,
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                response.turn_id,
                item,
                /*started_at_ms*/ None,
                response.completed_at_ms,
            ))
        }
        EventMsg::CollabAgentSpawnBegin(begin_event) => {
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: begin_event.call_id,
                tool: CollabAgentTool::SpawnAgent,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: begin_event.sender_thread_id.to_string(),
                receiver_thread_ids: Vec::new(),
                receiver_agents: Vec::new(),
                prompt: Some(begin_event.prompt),
                model: Some(begin_event.model),
                reasoning_effort: Some(begin_event.reasoning_effort),
                agents_states: HashMap::new(),
            };
            ServerNotification::ItemStarted(ItemStartedNotification::new(
                thread_id,
                turn_id,
                item,
                begin_event.started_at_ms,
            ))
        }
        EventMsg::CollabAgentSpawnEnd(end_event) => {
            let has_receiver = end_event.new_thread_id.is_some();
            let status = match &end_event.status {
                codex_protocol::protocol::AgentStatus::Errored(_)
                | codex_protocol::protocol::AgentStatus::NotFound => {
                    CollabAgentToolCallStatus::Failed
                }
                _ if has_receiver => CollabAgentToolCallStatus::Completed,
                _ => CollabAgentToolCallStatus::Failed,
            };
            let (receiver_thread_ids, receiver_agents, agents_states) =
                match end_event.new_thread_id {
                    Some(id) => {
                        let receiver_id = id.to_string();
                        let received_status = CollabAgentState::from(end_event.status.clone());
                        (
                            vec![receiver_id.clone()],
                            vec![CollabAgentRef {
                                thread_id: receiver_id.clone(),
                                agent_ref: None,
                                task_path: None,
                                agent_nickname: end_event.new_agent_nickname,
                                agent_role: end_event.new_agent_role,
                            }],
                            [(receiver_id, received_status)].into_iter().collect(),
                        )
                    }
                    None => (Vec::new(), Vec::new(), HashMap::new()),
                };
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: end_event.call_id,
                tool: CollabAgentTool::SpawnAgent,
                status,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: end_event.sender_thread_id.to_string(),
                receiver_thread_ids,
                receiver_agents,
                prompt: Some(end_event.prompt),
                model: Some(end_event.model),
                reasoning_effort: Some(end_event.reasoning_effort),
                agents_states,
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                item,
                /*started_at_ms*/ None,
                end_event.completed_at_ms,
            ))
        }
        EventMsg::CollabAgentInteractionBegin(begin_event) => {
            let receiver_thread_ids = vec![begin_event.receiver_thread_id.to_string()];
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: begin_event.call_id,
                tool: CollabAgentTool::SendInput,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: begin_event.sender_thread_id.to_string(),
                receiver_thread_ids,
                receiver_agents: Vec::new(),
                prompt: Some(begin_event.prompt),
                model: None,
                reasoning_effort: None,
                agents_states: HashMap::new(),
            };
            ServerNotification::ItemStarted(ItemStartedNotification::new(
                thread_id,
                turn_id,
                item,
                begin_event.started_at_ms,
            ))
        }
        EventMsg::CollabAgentInteractionEnd(end_event) => {
            let status = match &end_event.status {
                codex_protocol::protocol::AgentStatus::Errored(_)
                | codex_protocol::protocol::AgentStatus::NotFound => {
                    CollabAgentToolCallStatus::Failed
                }
                _ => CollabAgentToolCallStatus::Completed,
            };
            let receiver_id = end_event.receiver_thread_id.to_string();
            let received_status = CollabAgentState::from(end_event.status);
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: end_event.call_id,
                tool: CollabAgentTool::SendInput,
                status,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: end_event.sender_thread_id.to_string(),
                receiver_thread_ids: vec![receiver_id.clone()],
                receiver_agents: Vec::new(),
                prompt: Some(end_event.prompt),
                model: None,
                reasoning_effort: None,
                agents_states: [(receiver_id, received_status)].into_iter().collect(),
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                item,
                /*started_at_ms*/ None,
                end_event.completed_at_ms,
            ))
        }
        EventMsg::SubAgentActivity(activity) => {
            let item = ThreadItemPayload::SubAgentActivity {
                model: activity.model,
                reasoning_effort: activity.reasoning_effort,
                id: activity.event_id,
                kind: activity.kind.into(),
                agent_thread_id: activity.agent_thread_id.to_string(),
                agent_path: String::from(activity.agent_path),
                prompt: activity.prompt,
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                item,
                /*started_at_ms*/ None,
                activity.occurred_at_ms,
            ))
        }
        EventMsg::CollabWaitingBegin(begin_event) => {
            let receiver_thread_ids = begin_event
                .receiver_thread_ids
                .iter()
                .map(ToString::to_string)
                .collect();
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: begin_event.call_id,
                tool: CollabAgentTool::Wait,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: begin_event.sender_thread_id.to_string(),
                receiver_thread_ids,
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: HashMap::new(),
            };
            ServerNotification::ItemStarted(ItemStartedNotification {
                deadline_at_ms: begin_event.deadline_at_ms,
                ..ItemStartedNotification::new(thread_id, turn_id, item, begin_event.started_at_ms)
            })
        }
        EventMsg::CollabWaitingEnd(end_event) => {
            let status = if end_event.statuses.values().any(|status| {
                matches!(
                    status,
                    codex_protocol::protocol::AgentStatus::Errored(_)
                        | codex_protocol::protocol::AgentStatus::NotFound
                )
            }) {
                CollabAgentToolCallStatus::Failed
            } else {
                CollabAgentToolCallStatus::Completed
            };
            let receiver_thread_ids = end_event.statuses.keys().map(ToString::to_string).collect();
            let agents_states = end_event
                .statuses
                .iter()
                .map(|(id, status)| (id.to_string(), CollabAgentState::from(status.clone())))
                .collect();
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: end_event.call_id,
                tool: CollabAgentTool::Wait,
                status,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: end_event.sender_thread_id.to_string(),
                receiver_thread_ids,
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states,
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                item,
                /*started_at_ms*/ None,
                end_event.completed_at_ms,
            ))
        }
        EventMsg::CollabCloseBegin(begin_event) => {
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: begin_event.call_id,
                tool: CollabAgentTool::CloseAgent,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: begin_event.sender_thread_id.to_string(),
                receiver_thread_ids: vec![begin_event.receiver_thread_id.to_string()],
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: HashMap::new(),
            };
            ServerNotification::ItemStarted(ItemStartedNotification::new(
                thread_id,
                turn_id,
                item,
                begin_event.started_at_ms,
            ))
        }
        EventMsg::CollabCloseEnd(end_event) => {
            let status = match &end_event.status {
                codex_protocol::protocol::AgentStatus::Errored(_)
                | codex_protocol::protocol::AgentStatus::NotFound => {
                    CollabAgentToolCallStatus::Failed
                }
                _ => CollabAgentToolCallStatus::Completed,
            };
            let receiver_id = end_event.receiver_thread_id.to_string();
            let agents_states = [(
                receiver_id.clone(),
                CollabAgentState::from(end_event.status),
            )]
            .into_iter()
            .collect();
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: end_event.call_id,
                tool: CollabAgentTool::CloseAgent,
                status,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: end_event.sender_thread_id.to_string(),
                receiver_thread_ids: vec![receiver_id],
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states,
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                item,
                /*started_at_ms*/ None,
                end_event.completed_at_ms,
            ))
        }
        EventMsg::CollabResumeBegin(begin_event) => {
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: begin_event.call_id,
                tool: CollabAgentTool::ResumeAgent,
                status: CollabAgentToolCallStatus::InProgress,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: begin_event.sender_thread_id.to_string(),
                receiver_thread_ids: vec![begin_event.receiver_thread_id.to_string()],
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: HashMap::new(),
            };
            ServerNotification::ItemStarted(ItemStartedNotification::new(
                thread_id,
                turn_id,
                item,
                begin_event.started_at_ms,
            ))
        }
        EventMsg::CollabResumeEnd(end_event) => {
            let status = match &end_event.status {
                codex_protocol::protocol::AgentStatus::Errored(_)
                | codex_protocol::protocol::AgentStatus::NotFound => {
                    CollabAgentToolCallStatus::Failed
                }
                _ => CollabAgentToolCallStatus::Completed,
            };
            let receiver_id = end_event.receiver_thread_id.to_string();
            let agents_states = [(
                receiver_id.clone(),
                CollabAgentState::from(end_event.status),
            )]
            .into_iter()
            .collect();
            let item = ThreadItemPayload::CollabAgentToolCall {
                lifecycle: None,
                id: end_event.call_id,
                tool: CollabAgentTool::ResumeAgent,
                status,
                observe_commentary: None,
                wake_on_completion: None,
                target_messages: None,
                queue_input: None,
                input_batch: None,
                mailbox_input: None,
                sender_thread_id: end_event.sender_thread_id.to_string(),
                receiver_thread_ids: vec![receiver_id],
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states,
            };
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                item,
                /*started_at_ms*/ None,
                end_event.completed_at_ms,
            ))
        }
        EventMsg::AgentMessageContentDelta(event) => {
            let codex_protocol::protocol::AgentMessageContentDeltaEvent { item_id, delta, .. } =
                event;
            ServerNotification::AgentMessageDelta(AgentMessageDeltaNotification {
                thread_id,
                turn_id,
                item_id,
                delta,
            })
        }
        EventMsg::PlanDelta(event) => ServerNotification::PlanDelta(PlanDeltaNotification {
            thread_id,
            turn_id,
            item_id: event.item_id,
            delta: event.delta,
        }),
        EventMsg::ReasoningContentDelta(event) => {
            ServerNotification::ReasoningSummaryTextDelta(ReasoningSummaryTextDeltaNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                delta: event.delta,
                summary_index: event.summary_index,
            })
        }
        EventMsg::ReasoningRawContentDelta(event) => {
            ServerNotification::ReasoningTextDelta(ReasoningTextDeltaNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                delta: event.delta,
                content_index: event.content_index,
            })
        }
        EventMsg::AgentReasoningSectionBreak(event) => {
            ServerNotification::ReasoningSummaryPartAdded(ReasoningSummaryPartAddedNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                summary_index: event.summary_index,
            })
        }
        EventMsg::ItemStarted(item_started_event) => {
            let deadline_at_ms = match &item_started_event.item {
                TurnItem::CommandExecution(item) => item.deadline_at_ms,
                TurnItem::CollabAgentToolCall(item) => item.deadline_at_ms,
                TurnItem::UserMessage(_)
                | TurnItem::FunctionCallOutput(_)
                | TurnItem::HookPrompt(_)
                | TurnItem::AgentMessage(_)
                | TurnItem::Plan(_)
                | TurnItem::Reasoning(_)
                | TurnItem::DynamicToolCall(_)
                | TurnItem::MailboxRead(_)
                | TurnItem::SubAgentActivity(_)
                | TurnItem::UserAgentControl(_)
                | TurnItem::WebSearch(_)
                | TurnItem::ImageView(_)
                | TurnItem::Extension(_)
                | TurnItem::ImageGeneration(_)
                | TurnItem::EnteredReviewMode(_)
                | TurnItem::ExitedReviewMode(_)
                | TurnItem::FileChange(_)
                | TurnItem::McpToolCall(_)
                | TurnItem::ContextCompaction(_) => None,
            };
            ServerNotification::ItemStarted(ItemStartedNotification {
                deadline_at_ms,
                ..ItemStartedNotification::new(
                    thread_id,
                    turn_id,
                    ThreadItemPayload::from(item_started_event.item),
                    item_started_event.started_at_ms,
                )
            })
        }
        EventMsg::ItemCompleted(item_completed_event) => {
            let mut notification = ItemCompletedNotification::new(
                thread_id,
                turn_id,
                ThreadItemPayload::from(item_completed_event.item),
                item_completed_event.started_at_ms,
                item_completed_event.completed_at_ms,
            );
            notification.content_token_count = item_completed_event.content_token_count;
            ServerNotification::ItemCompleted(notification)
        }
        EventMsg::ContextCompactionStatus(event) => {
            ServerNotification::ContextCompactionStatus(ContextCompactionStatusNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                message: event.message,
            })
        }
        EventMsg::ContextCompactionSummaryUpdated(event) => {
            ServerNotification::ContextCompactionSummaryUpdated(
                ContextCompactionSummaryUpdatedNotification {
                    thread_id,
                    item: ThreadItem::from(&event),
                    turn_id: event.turn_id,
                },
            )
        }
        EventMsg::PatchApplyUpdated(event) => {
            ServerNotification::FileChangePatchUpdated(FileChangePatchUpdatedNotification {
                thread_id,
                turn_id,
                item_id: event.call_id,
                changes: convert_patch_changes(&event.changes),
            })
        }
        EventMsg::ExecCommandBegin(exec_command_begin_event) => {
            ServerNotification::ItemStarted(ItemStartedNotification {
                deadline_at_ms: exec_command_begin_event.deadline_at_ms,
                ..ItemStartedNotification::new(
                    thread_id,
                    turn_id,
                    build_command_execution_begin_item(&exec_command_begin_event),
                    exec_command_begin_event.started_at_ms,
                )
            })
        }
        EventMsg::ExecCommandOutputDelta(exec_command_output_delta_event) => {
            let item_id = exec_command_output_delta_event.call_id;
            let delta = String::from_utf8_lossy(&exec_command_output_delta_event.chunk).to_string();
            ServerNotification::CommandExecutionOutputDelta(
                CommandExecutionOutputDeltaNotification {
                    thread_id,
                    turn_id,
                    item_id,
                    delta,
                },
            )
        }
        EventMsg::TerminalInteraction(terminal_event) => {
            ServerNotification::TerminalInteraction(TerminalInteractionNotification {
                thread_id,
                turn_id,
                item_id: terminal_event.call_id,
                process_id: terminal_event.process_id,
                stdin: terminal_event.stdin,
                deadline_at_ms: terminal_event.deadline_at_ms,
                wait: terminal_event.wait.map(|wait| match wait {
                    codex_protocol::protocol::TerminalWaitEvent::Started {
                        interaction_id,
                        started_at_ms,
                        mode,
                    } => TerminalWait::Started {
                        interaction_id,
                        started_at_ms,
                        mode: match mode {
                            codex_protocol::protocol::TerminalWaitMode::Timed => {
                                TerminalWaitMode::Timed
                            }
                            codex_protocol::protocol::TerminalWaitMode::UntilExit => {
                                TerminalWaitMode::UntilExit
                            }
                        },
                    },
                    codex_protocol::protocol::TerminalWaitEvent::Finished {
                        interaction_id,
                        elapsed_ms,
                        reason,
                    } => TerminalWait::Finished {
                        interaction_id,
                        elapsed_ms,
                        reason: match reason {
                            codex_protocol::protocol::TerminalWaitCompletionReason::Exited => {
                                TerminalWaitCompletionReason::Exited
                            }
                            codex_protocol::protocol::TerminalWaitCompletionReason::Timeout => {
                                TerminalWaitCompletionReason::Timeout
                            }
                            codex_protocol::protocol::TerminalWaitCompletionReason::Input => {
                                TerminalWaitCompletionReason::Input
                            }
                            codex_protocol::protocol::TerminalWaitCompletionReason::Cancelled => {
                                TerminalWaitCompletionReason::Cancelled
                            }
                            codex_protocol::protocol::TerminalWaitCompletionReason::Failed => {
                                TerminalWaitCompletionReason::Failed
                            }
                        },
                    },
                }),
            })
        }
        EventMsg::ExecCommandEnd(exec_command_end_event) => {
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                thread_id,
                turn_id,
                build_command_execution_end_item(&exec_command_end_event),
                /*started_at_ms*/ None,
                exec_command_end_event.completed_at_ms,
            ))
        }
        _ => unreachable!("unsupported item event"),
    }
}

#[cfg(test)]
#[path = "event_mapping_deadline_tests.rs"]
mod deadline_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::CollabResumeBeginEvent;
    use codex_protocol::protocol::CollabResumeEndEvent;
    use codex_protocol::protocol::ContextCompactionStatusEvent;
    use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
    use codex_protocol::protocol::ExecOutputStream;
    use pretty_assertions::assert_eq;

    #[test]
    fn assistant_completion_count_is_optional_envelope_metadata() {
        let item = codex_protocol::items::TurnItem::AgentMessage(
            codex_protocol::items::AgentMessageItem {
                attribution: None,
                input: None,
                sub_agent_completion: None,
                moderation: None,
                id: "answer".into(),
                content: vec![codex_protocol::items::AgentMessageContent::Text {
                    text: "Answer".into(),
                }],
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            },
        );
        let payload = ThreadItemPayload::from(item.clone());
        for count in [None, Some(0), Some(23)] {
            let event = codex_protocol::protocol::ItemCompletedEvent {
                thread_id: ThreadId::new(),
                turn_id: "turn".into(),
                item: item.clone(),
                content_token_count: count,
                started_at_ms: Some(1),
                completed_at_ms: 2,
            };
            let mut expected = ItemCompletedNotification::new(
                "thread".into(),
                "turn".into(),
                payload.clone(),
                /*started_at_ms*/ Some(1),
                /*completed_at_ms*/ 2,
            );
            expected.content_token_count = count;
            assert_item_completed_server_notification(
                item_event_to_server_notification(EventMsg::ItemCompleted(event), "thread", "turn"),
                expected.clone(),
            );
            let mut wire = serde_json::to_value(&expected).unwrap();
            assert_eq!(
                wire.get("contentTokenCount"),
                Some(&serde_json::json!(count))
            );
            wire.as_object_mut().unwrap().remove("contentTokenCount");
            expected.content_token_count = None;
            assert_eq!(
                serde_json::from_value::<ItemCompletedNotification>(wire).unwrap(),
                expected,
            );
        }
    }

    fn assert_item_started_server_notification(
        notification: ServerNotification,
        expected: ItemStartedNotification,
    ) {
        match notification {
            ServerNotification::ItemStarted(payload) => assert_eq!(payload, expected),
            other => panic!("expected item started notification, got {other:?}"),
        }
    }

    fn assert_item_completed_server_notification(
        notification: ServerNotification,
        expected: ItemCompletedNotification,
    ) {
        match notification {
            ServerNotification::ItemCompleted(payload) => assert_eq!(payload, expected),
            other => panic!("expected item completed notification, got {other:?}"),
        }
    }

    fn assert_command_execution_output_delta_server_notification(
        notification: ServerNotification,
        expected: CommandExecutionOutputDeltaNotification,
    ) {
        match notification {
            ServerNotification::CommandExecutionOutputDelta(payload) => {
                assert_eq!(payload, expected)
            }
            other => panic!("expected command execution output delta, got {other:?}"),
        }
    }

    #[test]
    fn collab_resume_begin_maps_to_item_started_resume_agent() {
        let event = CollabResumeBeginEvent {
            call_id: "call-1".to_string(),
            started_at_ms: 123,
            sender_thread_id: ThreadId::new(),
            receiver_thread_id: ThreadId::new(),
            receiver_agent_nickname: None,
            receiver_agent_role: None,
        };

        let notification = item_event_to_server_notification(
            EventMsg::CollabResumeBegin(event.clone()),
            "thread-1",
            "turn-1",
        );
        assert_item_started_server_notification(
            notification,
            ItemStartedNotification::new(
                "thread-1".to_string(),
                "turn-1".to_string(),
                ThreadItemPayload::CollabAgentToolCall {
                    lifecycle: None,
                    id: event.call_id,
                    tool: CollabAgentTool::ResumeAgent,
                    status: CollabAgentToolCallStatus::InProgress,
                    observe_commentary: None,
                    wake_on_completion: None,
                    target_messages: None,
                    queue_input: None,
                    input_batch: None,
                    mailbox_input: None,
                    sender_thread_id: event.sender_thread_id.to_string(),
                    receiver_thread_ids: vec![event.receiver_thread_id.to_string()],
                    receiver_agents: Vec::new(),
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
                    agents_states: HashMap::new(),
                },
                event.started_at_ms,
            ),
        );
    }

    #[test]
    fn collab_resume_end_maps_to_item_completed_resume_agent() {
        let event = CollabResumeEndEvent {
            call_id: "call-2".to_string(),
            completed_at_ms: 456,
            sender_thread_id: ThreadId::new(),
            receiver_thread_id: ThreadId::new(),
            receiver_agent_nickname: None,
            receiver_agent_role: None,
            status: codex_protocol::protocol::AgentStatus::NotFound,
        };

        let receiver_id = event.receiver_thread_id.to_string();
        let notification = item_event_to_server_notification(
            EventMsg::CollabResumeEnd(event.clone()),
            "thread-2",
            "turn-2",
        );
        assert_item_completed_server_notification(
            notification,
            ItemCompletedNotification::new(
                "thread-2".to_string(),
                "turn-2".to_string(),
                ThreadItemPayload::CollabAgentToolCall {
                    lifecycle: None,
                    id: event.call_id,
                    tool: CollabAgentTool::ResumeAgent,
                    status: CollabAgentToolCallStatus::Failed,
                    observe_commentary: None,
                    wake_on_completion: None,
                    target_messages: None,
                    queue_input: None,
                    input_batch: None,
                    mailbox_input: None,
                    sender_thread_id: event.sender_thread_id.to_string(),
                    receiver_thread_ids: vec![receiver_id.clone()],
                    receiver_agents: Vec::new(),
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
                    agents_states: [(
                        receiver_id,
                        CollabAgentState::from(codex_protocol::protocol::AgentStatus::NotFound),
                    )]
                    .into_iter()
                    .collect(),
                },
                /*started_at_ms*/ None,
                event.completed_at_ms,
            ),
        );
    }

    #[test]
    fn exec_command_output_delta_maps_to_command_execution_output_delta() {
        let notification = item_event_to_server_notification(
            EventMsg::ExecCommandOutputDelta(ExecCommandOutputDeltaEvent {
                call_id: "call-1".to_string(),
                stream: ExecOutputStream::Stdout,
                chunk: b"hello".to_vec(),
            }),
            "thread-1",
            "turn-1",
        );

        assert_command_execution_output_delta_server_notification(
            notification,
            CommandExecutionOutputDeltaNotification {
                thread_id: "thread-1".to_string(),
                turn_id: "turn-1".to_string(),
                item_id: "call-1".to_string(),
                delta: "hello".to_string(),
            },
        );
    }

    #[test]
    fn context_compaction_status_maps_to_serialized_notification() {
        let notification = item_event_to_server_notification(
            EventMsg::ContextCompactionStatus(ContextCompactionStatusEvent {
                item_id: "item-1".to_string(),
                message: "Decoding".to_string(),
            }),
            "thread-1",
            "turn-1",
        );
        assert_eq!(
            serde_json::to_value(notification).expect("serialize status notification"),
            serde_json::json!({
                "method": "item/contextCompaction/status",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "item-1",
                    "message": "Decoding",
                },
            })
        );
    }

    #[test]
    fn late_compaction_display_update_uses_original_item_and_turn() -> anyhow::Result<()> {
        let notification = item_event_to_server_notification(
            EventMsg::ContextCompactionSummaryUpdated(
                codex_protocol::protocol::ContextCompactionSummaryUpdatedEvent {
                    turn_id: "original-turn".into(),
                    item: codex_protocol::items::ContextCompactionItem {
                        id: "original-item".into(),
                        summary_pending: false,
                        summary: None,
                        message: Some("Decoded handoff".into()),
                        decode_error: Some("Sanitized diagnostic".into()),
                        available_skills: vec!["installed-skill".into()],
                    },
                    started_at_ms: Some(12),
                    completed_at_ms: 34,
                },
            ),
            "thread-1",
            "newer-turn",
        );
        assert_eq!(
            serde_json::to_value(notification)?,
            serde_json::json!({
                "method": "item/contextCompaction/summaryUpdated",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "original-turn",
                    "item": {
                        "type": "contextCompaction",
                        "id": "original-item",
                        "summaryPending": false,
                        "summary": null,
                        "message": "Decoded handoff",
                        "decodeError": "Sanitized diagnostic",
                        "availableSkills": ["installed-skill"],
                        "startedAtMs": 12,
                        "completedAtMs": 34,
                    },
                },
            })
        );
        Ok(())
    }
}

use super::*;
use codex_protocol::protocol::agent_delivery_receipt_from_response_item_id;
use pretty_assertions::assert_eq;
use test_case::test_case;

#[test_case(ThreadHistoryMode::Legacy, None, SubAgentCompletionModelVisibility::NotVisible; "legacy_default_upward")]
#[test_case(ThreadHistoryMode::Paginated, None, SubAgentCompletionModelVisibility::NotVisible; "paginated_default_upward")]
#[test_case(ThreadHistoryMode::Legacy, Some("fx"), SubAgentCompletionModelVisibility::Visible; "legacy_explicit_passive")]
#[test_case(ThreadHistoryMode::Paginated, Some("fx"), SubAgentCompletionModelVisibility::Visible; "paginated_explicit_passive")]
#[test_case(ThreadHistoryMode::Legacy, Some("x"), SubAgentCompletionModelVisibility::NotVisible; "legacy_presentation_only")]
#[test_case(ThreadHistoryMode::Paginated, Some("x"), SubAgentCompletionModelVisibility::NotVisible; "paginated_presentation_only")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_final_receipt_is_live_only_and_keeps_original_authorship(
    history_mode: ThreadHistoryMode,
    response_handling: Option<&str>,
    expected_visibility: SubAgentCompletionModelVisibility,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const PROMPT: &str = "ask Main for the receipt contract";
    const MESSAGE: &str = "please provide the receipt contract";
    const ANSWER: &str = "Main owns this final answer.";
    const CALL_ID: &str = "ask-main-receipt";
    let server = start_mock_server().await;
    let test = test_codex()
        .with_history_mode(history_mode)
        .with_config(|config| {
            config.features.enable(Feature::Collab).expect("enable V1");
            config
                .features
                .disable(Feature::MultiAgentV2)
                .expect("disable V2");
        })
        .build_with_auto_env(&server)
        .await?;
    let main_id = test.session_configured.thread_id;
    let child_id = test
        .codex
        .spawn_agent(UserAgentSpawnOptions {
            response_handling: UserAgentResponseHandling::Presentation,
            ..Default::default()
        })
        .await?
        .target_thread_id;
    let child = test.thread_manager.get_thread(child_id).await?;
    // Omitted upward handling has no reverse observation. Explicitly cancelled f/x
    // flags still select passive handling; an empty flag string is invalid.
    let mut send_args = json!({"target": "Main", "message": MESSAGE});
    if let Some(response_handling) = response_handling {
        send_args["w"] = json!(response_handling);
    }
    let invocation = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, PROMPT) && !body_contains(request, CALL_ID)
        },
        sse(vec![
            ev_response_created("receipt-child"),
            ev_function_call_with_namespace(
                CALL_ID,
                MULTI_AGENT_V1_NAMESPACE,
                "send_input",
                &serde_json::to_string(&send_args)?,
            ),
            ev_completed("receipt-child"),
        ]),
    )
    .await;
    let child_done = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, CALL_ID),
        sse(vec![
            ev_response_created("receipt-child-done"),
            ev_assistant_message("receipt-child-message", "Child finished asking."),
            ev_completed("receipt-child-done"),
        ]),
    )
    .await;
    let root_reply = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            body_contains(request, "<agent_message>") && body_contains(request, MESSAGE)
        },
        sse(vec![
            ev_response_created("receipt-root"),
            ev_assistant_message("receipt-root-message", ANSWER),
            ev_completed("receipt-root"),
        ]),
    )
    .await;
    test.codex
        .prompt_live_agent(
            &child_id.to_string(),
            vec![UserInput::Text {
                text: PROMPT.to_string(),
                text_elements: Vec::new(),
            }],
            UserAgentResponseHandling::Presentation,
        )
        .await?;
    wait_for_request_containing_text(&invocation, PROMPT).await?;
    let continuation = wait_for_request_containing_text(&child_done, CALL_ID).await?;
    assert_eq!(
        serde_json::from_str::<Value>(
            &continuation
                .function_call_output_text(CALL_ID)
                .expect("send_input admission result"),
        )?,
        json!({"status": "submitted"}),
        "Main must accept the input before receipt delivery is checked",
    );
    wait_for_request_containing_text(&root_reply, MESSAGE).await?;

    if response_handling.is_none() {
        wait_for_terminal_status(child.as_ref()).await?;
        wait_for_terminal_status(test.codex.as_ref()).await?;
        child.flush_rollout().await?;
        let history = test
            .thread_store
            .load_canonical_artifact_segments(LoadThreadHistoryParams {
                thread_id: child_id,
                include_archived: false,
            })
            .await?;
        let completed = history
            .segments
            .iter()
            .flatten()
            .find_map(|item| match item {
                RolloutItem::EventMsg {
                    event: EventMsg::ItemCompleted(event),
                    ..
                } => match &event.item {
                    TurnItem::CollabAgentToolCall(call) if call.id == CALL_ID => Some(call),
                    _ => None,
                },
                _ => None,
            })
            .context("completed upward send")?;
        assert_eq!(
            (
                completed.status,
                completed.observe_commentary,
                completed.wake_on_completion
            ),
            (
                codex_protocol::items::CollabAgentToolCallStatus::Completed,
                Some(false),
                None
            ),
        );
        for item in history.segments.iter().flatten() {
            if let RolloutItem::AgentResponseObservation(observation) = item
                && observation.observer_thread_id == child_id
                && observation.target_thread_id == main_id
            {
                assert_eq!(
                    (observation.pending_commentary, observation.final_delivery),
                    (false, AgentResponseFinalDelivery::None),
                );
            }
        }
        const FOLLOWUP: &str = "Continue the child without subscribing to Main.";
        let followup = mount_sse_once_match(
            &server,
            |request: &wiremock::Request| body_contains(request, FOLLOWUP),
            sse(vec![
                ev_response_created("upward-default-followup"),
                ev_completed("upward-default-followup"),
            ]),
        )
        .await;
        child
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: FOLLOWUP.into(),
                text_elements: Vec::new(),
            }]))
            .await?;
        let request = wait_for_request_containing_text(&followup, FOLLOWUP).await?;
        assert!(
            !request.body_json().to_string().contains(ANSWER),
            "omitted upward handling must leave Main's answer out of child model context",
        );
        wait_for_terminal_status(child.as_ref()).await?;
        return Ok(());
    }

    let mut receipts = Vec::new();
    let mut root_child_completion = None;
    wait_for_event(test.codex.as_ref(), |event| {
        let EventMsg::ItemCompleted(event) = event else {
            return false;
        };
        let TurnItem::AgentMessage(item) = &event.item else {
            return false;
        };
        if agent_delivery_receipt_from_response_item_id(&item.id).is_some() {
            receipts.push(item.clone());
        }
        if item.has_sub_agent_completion_identity()
            && serde_json::to_string(&item.content)
                .is_ok_and(|text| text.contains("Child finished asking."))
        {
            root_child_completion = Some(item.clone());
        }
        root_child_completion.is_some()
            && (expected_visibility == SubAgentCompletionModelVisibility::NotVisible
                || !receipts.is_empty())
    })
    .await;
    if expected_visibility == SubAgentCompletionModelVisibility::Visible {
        assert_eq!(receipts.len(), 1);
        let receipt = &receipts[0];
        assert_eq!(
            agent_delivery_receipt_from_response_item_id(&receipt.id),
            Some((
                test.session_configured.thread_id,
                child_id,
                MessagePhase::FinalAnswer,
                expected_visibility,
            ))
        );
        assert_eq!(
            serde_json::to_value(&receipt.content)?,
            json!([{"type": "Text", "text": ANSWER}])
        );
        assert!(!receipt.is_attributed_agent_input_presentation());
    } else {
        assert!(receipts.is_empty(), "x must not emit an extra root receipt");
    }
    let completion = wait_for_event_match(child.as_ref(), |event| {
        let EventMsg::ItemCompleted(event) = event else {
            return None;
        };
        let TurnItem::AgentMessage(item) = &event.item else {
            return None;
        };
        item.has_sub_agent_completion_identity()
            .then(|| item.clone())
    })
    .await;
    // Reverse observation has no native parent binding to supply a display reference.
    // Hidden observation instead resolves Main's path without adding model context.
    let expected_reference = match expected_visibility {
        SubAgentCompletionModelVisibility::Visible => main_id.to_string(),
        SubAgentCompletionModelVisibility::NotVisible => "/root".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&completion.content)?,
        json!([{"type": "Text", "text": format!("Agent final answer from `{expected_reference}`:\n\n{ANSWER}")}]),
        "child keeps the canonical Main-authored completion"
    );
    assert_eq!(
        sub_agent_completion_model_visibility_from_response_item_id(&completion.id),
        Some(expected_visibility),
    );
    wait_for_terminal_status(child.as_ref()).await?;
    wait_for_terminal_status(test.codex.as_ref()).await?;
    if expected_visibility == SubAgentCompletionModelVisibility::NotVisible {
        // The recipient event is emitted before the independently spawned delivery worker
        // attempts the root mirror. Check its absence beyond that event boundary.
        assert!(
            timeout(
                Duration::from_millis(250),
                wait_for_event_match(test.codex.as_ref(), |event| {
                    let EventMsg::ItemCompleted(event) = event else {
                        return None;
                    };
                    let TurnItem::AgentMessage(item) = &event.item else {
                        return None;
                    };
                    agent_delivery_receipt_from_response_item_id(&item.id)
                }),
            )
            .await
            .is_err(),
            "presentation-only delivery must not mirror a root receipt",
        );
    }
    child.flush_rollout().await?;
    let child_history = test
        .thread_store
        .load_canonical_artifact_segments(LoadThreadHistoryParams {
            thread_id: child_id,
            include_archived: false,
        })
        .await?;
    let child_presentations = child_history
        .segments
        .iter()
        .flatten()
        .filter_map(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::ItemCompleted(event),
                ..
            } if event.item.id() == completion.id => Some(event.item.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        serde_json::to_value(child_presentations)?,
        serde_json::to_value(vec![TurnItem::AgentMessage(completion)])?,
        "recipient presentation remains durable for passive and x delivery",
    );
    test.codex.flush_rollout().await?;
    let root_history = test
        .thread_store
        .load_canonical_artifact_segments(LoadThreadHistoryParams {
            thread_id: test.session_configured.thread_id,
            include_archived: false,
        })
        .await?;
    let root_json = serde_json::to_string(&root_history.segments)?;
    for receipt in &receipts {
        assert!(
            !root_json.contains(&receipt.id),
            "receipt is never persisted"
        );
    }
    let root_child_completion = root_child_completion.expect("ordinary child completion");
    let root_presentations = root_history
        .segments
        .iter()
        .flatten()
        .filter_map(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::ItemCompleted(event),
                ..
            } if event.item.id() == root_child_completion.id => Some(event.item.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        serde_json::to_value(root_presentations)?,
        serde_json::to_value(vec![TurnItem::AgentMessage(root_child_completion)])?,
        "Main keeps its ordinary durable child-completion oversight",
    );
    for reference in [main_id.to_string(), "/root".to_string()] {
        assert!(!root_json.contains(&format!("Agent final answer from `{reference}`")));
    }

    let follow_up = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| body_contains(request, "check receipt isolation"),
        sse(vec![
            ev_response_created("receipt-check"),
            ev_assistant_message("receipt-check-message", "Checked."),
            ev_completed("receipt-check"),
        ]),
    )
    .await;
    test.submit_turn("check receipt isolation").await?;
    let request = follow_up.single_request();
    for receipt in &receipts {
        assert!(!request.body_contains_text(&receipt.id));
    }
    assert!(
        !request.body_contains_text("Agent final answer from"),
        "no receipt echo enters Main's model context"
    );
    assert_eq!(
        root_reply.requests().len(),
        1,
        "no receipt-driven Main wake"
    );
    assert_eq!(
        // ResponseMock records before the custom matcher runs, so Main's concurrent
        // request can also be captured here. Count only this child's tool continuation;
        // an unintended subsequent child request would retain the same call in history.
        child_done
            .requests()
            .iter()
            .filter(|request| request.has_function_call(CALL_ID))
            .count(),
        1,
        "receipt cannot start a child turn"
    );
    Ok(())
}

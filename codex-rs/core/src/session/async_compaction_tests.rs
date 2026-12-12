//! Background compaction eligibility and cancellation.

use super::*;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_login::CodexAuth;
use codex_protocol::items::TurnItem;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TokenUsage;
use codex_rollout::RolloutRecorder;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::time::timeout;

#[test_case::test_case(CompactionTrigger::Auto, false; "optional ready adoption")]
#[test_case::test_case(CompactionTrigger::Manual, false; "manual ready reuse")]
#[test_case::test_case(CompactionTrigger::Auto, true; "optional ready adoption with summary")]
#[test_case::test_case(CompactionTrigger::Manual, true; "manual ready reuse with summary")]
#[tokio::test]
async fn cancelled_turn_skips_launch_but_preserves_existing_work(
    trigger: CompactionTrigger,
    decode_handoff: bool,
) {
    const WAIT: Duration = Duration::from_secs(/*secs*/ 10);
    const ORIGINAL: &str = "original turn captured by background compaction";
    const SUFFIX: &str = "live suffix added after background compaction capture";
    const CHECKPOINT: &str = "prepared-summary";
    const SUMMARY: &str = "Prepared handoff";
    const EXPIRED_AUDIO: &str = "file_expired_since_last_turn";

    let phase = CompactionPhase::MidTurn;
    let server = responses::start_mock_server().await;
    let mut provider =
        codex_model_provider_info::built_in_model_providers(/*openai_base_url*/ None)["openai"]
            .clone();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    provider.supports_websockets = false;
    let server_uri = server.uri();
    let (mut sess, mut turn, events) =
        crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            Vec::new(),
            move |config| {
                config.model = Some("gpt-5.2".to_string());
                config.model_context_window = Some(100_000);
                config.model_auto_compact_token_limit = Some(90_000);
                config.async_compaction_threshold_percent = 50;
                config.model_provider = provider;
                config.chatgpt_base_url = server_uri;
                config.remote_compaction_handoff_enabled = decode_handoff;
                config.features.enable(Feature::AsyncCompaction).unwrap();
                config.features.enable(Feature::RemoteCompaction).unwrap();
                config.features.disable(Feature::TokenBudget).unwrap();
            },
        )
        .await;
    let rollout_path = crate::session::tests::attach_thread_persistence(
        Arc::get_mut(&mut sess).expect("unique session"),
    )
    .await;
    crate::session::tests::update_turn_settings_for_test(
        Arc::get_mut(&mut turn).expect("unshared turn context"),
        |settings| {
            Arc::make_mut(&mut settings.model_info)
                .input_modalities
                .push(InputModality::Audio);
        },
    );
    let request = responses::mount_response_handler(&server, move |request| {
        if request.inputs_of_type("compaction_trigger").is_empty() {
            assert!(decode_handoff, "unexpected helper request");
            assert_eq!(
                request.body_json()["client_metadata"]["x-openai-subagent"],
                "compact"
            );
            return responses::sse_response(responses::sse(vec![
                responses::ev_assistant_message("summary", SUMMARY),
                responses::ev_completed("summary"),
            ]));
        }
        if request.body_json().to_string().contains(EXPIRED_AUDIO) {
            return wiremock::ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"message": "Invalid input: Unknown `file_id` in input content."}
            }));
        }
        responses::sse_response(responses::sse(vec![
            serde_json::json!({"type":"response.output_item.done", "item": {
                "type":"compaction", "encrypted_content":CHECKPOINT
            }}),
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": "prepared",
                    "usage": {
                        "input_tokens": 123,
                        "output_tokens": 777,
                        "total_tokens": 900
                    }
                }
            }),
        ]))
    })
    .await;
    let turn_cancellation = CancellationToken::new();
    let step = sess
        .capture_step_context(Arc::clone(&turn), &turn_cancellation)
        .await
        .expect("capture step");
    let rejected_file_id = "file_rejected_background_compaction";
    let original = ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: "user".to_string(),
        content: vec![
            ContentItem::InputText {
                text: ORIGINAL.to_string(),
            },
            ContentItem::InputAudio {
                audio: AudioReference::File {
                    file_id: rejected_file_id.to_string(),
                },
            },
            ContentItem::InputAudio {
                audio: AudioReference::File {
                    file_id: EXPIRED_AUDIO.to_string(),
                },
            },
        ],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    sess.replace_history(vec![original], /*reference_context_item*/ None)
        .await;
    sess.state
        .lock()
        .await
        .history
        .restore_rejected_audio_file_ids(std::collections::BTreeSet::from([
            rejected_file_id.to_string()
        ]));
    sess.update_token_usage_info(
        &turn,
        TokenUsage {
            input_tokens: 60_000,
            total_tokens: 60_000,
            ..Default::default()
        }
        .into(),
        /*includes_reasoning*/ false,
    )
    .await
    .expect("record usage");
    let status = super::super::context_window::context_window_token_status(&sess, &turn).await;
    assert!(!status.token_limit_reached);
    let world_state = Arc::new(WorldState::default());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let auth = sess.services.model_client.auth_owner();
    maybe_start(
        &sess,
        &step,
        &world_state,
        phase,
        &cancelled,
        &status,
        (Some("routing".to_string()), auth.clone()),
    )
    .await;
    assert!(
        sess.state
            .lock()
            .await
            .async_compaction
            .last_attempt
            .is_none()
    );
    assert_eq!(request.requests().len(), 0);

    // The same eligible work can launch on a live turn, then outlive its cancellation.
    maybe_start(
        &sess,
        &step,
        &world_state,
        phase,
        &turn_cancellation,
        &status,
        (Some("routing".to_string()), auth.clone()),
    )
    .await;
    turn_cancellation.cancel();
    maybe_start(
        &sess,
        &step,
        &world_state,
        phase,
        &turn_cancellation,
        &status,
        (Some("routing".to_string()), auth),
    )
    .await;
    // Wait for client publication before exercising either ready-result consumer.
    wait_for_background_compaction_for_test(&sess).await;
    sess.record_conversation_items(
        &turn,
        turn.model_info(),
        &[ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: SUFFIX.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }],
    )
    .await;
    if decode_handoff {
        timeout(WAIT, request.wait_for_request(/*index*/ 2))
            .await
            .expect("one provisional summary and two remote attempts");
    }
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event.msg, EventMsg::ContextCompactionSummaryUpdated(_)))
    );
    let next_step = sess
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await
        .expect("capture next step");
    match trigger {
        CompactionTrigger::Auto => {
            let candidate = take_ready(&sess, &turn).await.expect("published candidate");
            let mut client_session = sess.services.model_client.new_session();
            assert!(
                crate::compact_remote_v2::run_inline_remote_auto_compact_task(
                    Arc::clone(&sess),
                    Arc::clone(&next_step),
                    next_step,
                    &mut client_session,
                    world_state,
                    crate::session::inline_compaction::InlineCompactRun {
                        reason: CompactionReason::ContextLimit,
                        phase,
                        cancellation: &CancellationToken::new(),
                    },
                    Some(candidate),
                    crate::compact_remote_v2::CompactionFallback::Skip,
                )
                .await
                .expect("optional adoption")
            );
        }
        CompactionTrigger::Manual => {
            crate::compact_remote_v2::run_remote_compact_task(
                Arc::clone(&sess),
                next_step,
                world_state,
                &CancellationToken::new(),
            )
            .await
            .expect("manual compaction reuses the completed request");
        }
    }
    let history = sess.clone_history().await;
    let summaries = history
        .raw_items()
        .filter_map(|item| match item {
            ResponseItem::Compaction {
                encrypted_content, ..
            } => Some(encrypted_content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(summaries, [CHECKPOINT]);
    assert!(history.raw_items().any(|item| matches!(
        item,
        ResponseItem::Message { content, .. }
            if matches!(content.as_slice(), [ContentItem::InputText { text }] if text == SUFFIX)
    )));
    let requests = request.requests();
    let (remote_requests, helper_requests): (Vec<_>, Vec<_>) = requests
        .iter()
        .partition(|request| !request.inputs_of_type("compaction_trigger").is_empty());
    assert_eq!(
        (remote_requests.len(), helper_requests.len()),
        (2, usize::from(decode_handoff))
    );
    for (index, request) in remote_requests.iter().enumerate() {
        let body = request.body_json().to_string();
        assert!(body.contains(ORIGINAL));
        assert!(!body.contains(SUFFIX));
        assert!(!body.contains(rejected_file_id));
        assert_eq!(body.contains(EXPIRED_AUDIO), index == 0);
    }
    if let Some(request) = helper_requests.first() {
        let body = request.body_json().to_string();
        assert!(body.contains(ORIGINAL));
        for excluded in [SUFFIX, CHECKPOINT, rejected_file_id, EXPIRED_AUDIO] {
            assert!(
                !body.contains(excluded),
                "summary input contained {excluded}"
            );
        }
    }
    let completed = timeout(WAIT, async {
        loop {
            match events.recv().await.expect("live session events").msg {
                EventMsg::ItemCompleted(completed)
                    if matches!(completed.item, TurnItem::ContextCompaction(_)) =>
                {
                    break completed;
                }
                EventMsg::ContextCompactionSummaryUpdated(_) => {
                    panic!("summary arrived before installation");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("prepared compaction completed");
    let TurnItem::ContextCompaction(mut expected) = completed.item else {
        unreachable!("waited for the compaction item");
    };
    assert_eq!(
        (
            expected.summary_pending,
            expected.summary.as_deref(),
            expected.message.as_deref(),
            expected.decode_error.as_deref(),
        ),
        (decode_handoff, None, None, None)
    );
    if decode_handoff {
        let update = timeout(WAIT, async {
            loop {
                if let EventMsg::ContextCompactionSummaryUpdated(update) =
                    events.recv().await.expect("live session events").msg
                {
                    break update;
                }
            }
        })
        .await
        .expect("installed compaction summary update");
        expected.summary_pending = false;
        expected.summary = Some(SUMMARY.to_string());
        assert_eq!(
            (
                update.turn_id,
                serde_json::to_value(update.item).expect("serialize summary item"),
                update.started_at_ms,
                update.completed_at_ms,
            ),
            (
                completed.turn_id,
                serde_json::to_value(expected).expect("serialize expected item"),
                completed.started_at_ms,
                completed.completed_at_ms,
            )
        );
    }
    sess.flush_rollout()
        .await
        .expect("flush prepared checkpoint");
    let (items, _, parse_errors) = RolloutRecorder::load_rollout_items(&rollout_path)
        .await
        .expect("load prepared checkpoint");
    assert_eq!(parse_errors, 0);
    let checkpoints = items
        .iter()
        .filter_map(|item| match item {
            codex_history::RolloutItem::Compacted(item) => Some((
                item.compaction_response_id.as_deref(),
                item.compaction_summary_tokens,
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(checkpoints, vec![(Some("prepared"), Some(777))]);
    shutdown(&sess).await;
}

#[test_case::test_case(false; "all agents")]
#[test_case::test_case(true; "root only")]
#[tokio::test]
async fn root_only_controls_child_eligibility(root_only: bool) {
    let (sess, mut turn) = crate::session::tests::make_session_and_context().await;
    let features = &mut Arc::make_mut(&mut turn.config).features;
    features.enable(Feature::AsyncCompaction).unwrap();
    features
        .set_enabled(Feature::AsyncCompactionRootOnly, root_only)
        .unwrap();

    assert!(enabled(&sess, &turn));
    for source in [
        SessionSource::SubAgent(SubAgentSource::Review),
        SessionSource::Internal(InternalSessionSource::Guardian),
    ] {
        turn.session_source = source;
        assert_eq!(enabled(&sess, &turn), !root_only);
    }
}

//! Remote compaction owns model history; handoff summaries and reconciliation are display-only.

use anyhow::Context;
use anyhow::Result;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::CodexThread;
use codex_core::NewThread;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_core::compact::SUMMARIZATION_PROMPT;
use codex_core::config::CurrentTimeReminderConfig;
use codex_core::config::MultiAgentMessageDelivery;
use codex_core::config::RolloutBudgetConfig;
use codex_extension_api::ContextContributor;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::PromptFragment;
use codex_extension_api::TurnContextContributionInput;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_history::RolloutItem;
use codex_login::CodexAuth;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::UserShellCommandFinalDelivery;
use codex_protocol::protocol::UserShellCommandResponseHandling;
use codex_protocol::user_input::UserInput;
use codex_rollout::RolloutRecorder;
use codex_thread_store::LoadThreadHistoryParams;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::skip_if_wine_exec;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::StreamingSseRequest;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::submit_thread_settings;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_with_timeout;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::oneshot;
use tokio::time::timeout;
use wiremock::ResponseTemplate;

const WAIT: Duration = Duration::from_secs(/*secs*/ 30);
const SEED: &str = "Update the Playwright tests and capture screenshots of the retry flow.";
const ANSWER: &str = "The original visible answer";
const CHECKPOINT: &str = "CANONICAL_CHECKPOINT";
const SUMMARY: &str = "LOCAL_PRESENTATION_SUMMARY";
const SUMMARY_PROMPT: &str = "Summarize what the user asked, what was done, and what remains.";
const RECONCILIATION_PROMPT: &str = "Compare the handoff with the accepted checkpoint.";
const FOLLOWUP: &str = "After the remote checkpoint";
const INVENTORY: &str = "<skills_instructions>\n### Available skills\n- retained: retained skill\n</skills_instructions>";
const REJECTION: &str = "Synthetic invalid prompt";

fn handoff_test() -> TestCodexBuilder {
    test_codex()
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_info_override("gpt-5.5", |model| {
            model.supports_reasoning_effort_updates = true;
        })
        .with_model_info_override("gpt-5.4", |model| {
            model.supports_reasoning_effort_updates = true;
        })
        // Model-info overrides also select the overridden model.
        .with_model("gpt-5.5")
        .with_config(|config| {
            config.model_provider.supports_websockets = false;
            config.remote_compaction_handoff_fallback_model = Some("gpt-5.4".into());
        })
}

fn is_helper(body: &Value) -> bool {
    body["client_metadata"]["x-openai-subagent"] == "compact"
}

fn is_remote_checkpoint(body: &Value) -> bool {
    body["input"].as_array().is_some_and(|input| {
        input
            .iter()
            .any(|item| item["type"] == "compaction_trigger")
    })
}

fn checkpoint_events() -> Vec<Value> {
    vec![
        json!({
            "type": "response.output_item.done",
            "item": {"type": "compaction", "encrypted_content": CHECKPOINT},
        }),
        responses::ev_completed("checkpoint"),
    ]
}

fn summary_events() -> Vec<Value> {
    vec![
        responses::ev_assistant_message("summary", SUMMARY),
        responses::ev_completed("summary"),
    ]
}

fn assert_checkpoint_input(body: &Value) {
    let input = body["input"].as_array().expect("responses input");
    let checkpoints = input
        .iter()
        .filter(|item| item["type"] == "compaction")
        .map(|item| item["encrypted_content"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(checkpoints, [Some(CHECKPOINT)]);
    let serialized = body.to_string();
    assert!(!serialized.contains(SUMMARY));
    assert!(!serialized.contains(SUMMARY_PROMPT));
}

fn assert_default_summary_request(body: &Value, role: &str) {
    let prompt = body["input"]
        .as_array()
        .and_then(|input| input.last())
        .and_then(|task| task["content"][0]["text"].as_str())
        .expect("final handoff request");
    assert!(prompt.starts_with(SUMMARIZATION_PROMPT));
    assert!(prompt.contains("Omit secrets"));
    assert_final_summary_request(body, role, prompt);
}

fn assert_final_summary_request(body: &Value, role: &str, prompt: &str) {
    assert_eq!(body["tool_choice"], "none");
    let task = body["input"]
        .as_array()
        .and_then(|input| input.last())
        .expect("summary request after the captured conversation");
    assert_eq!(task["type"], "message");
    assert_eq!(task["role"], role);
    assert_eq!(
        task["content"],
        json!([{"type": "input_text", "text": prompt}])
    );
}

async fn submit_followup(thread: &CodexThread, prompt: &str) -> Result<()> {
    let submission = thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: prompt.into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let TurnInputSubmission::Started { turn_id, .. } = submission else {
        anyhow::bail!("follow-up did not start its own turn: {submission:?}");
    };
    let EventMsg::TurnComplete(terminal) = wait_for_event_with_timeout(
        thread,
        |event| matches!(event, EventMsg::TurnComplete(event) if event.turn_id == turn_id),
        WAIT,
    )
    .await
    else {
        unreachable!("waited for the follow-up turn to finish");
    };
    assert_eq!(terminal.error, None);
    Ok(())
}

#[derive(Clone, Copy)]
enum SummaryOutcome {
    Disabled,
    Primary,
    Fallback,
    Empty,
    RejectedHttp,
    RejectedStream,
}

#[test_case(SummaryOutcome::Disabled, None; "ordinary builder disables summary")]
#[test_case(SummaryOutcome::Primary, None; "current turn model summarizes when unset")]
#[test_case(SummaryOutcome::Primary, Some("gpt-5.4"); "configured summary model overrides current turn model")]
#[test_case(SummaryOutcome::Fallback, None; "empty summary uses healthy fallback")]
#[test_case(SummaryOutcome::Empty, None; "both summaries empty without undoing compaction")]
#[test_case(SummaryOutcome::RejectedHttp, None; "HTTP invalid prompt never retries on fallback")]
#[test_case(SummaryOutcome::RejectedStream, None; "SSE invalid prompt never retries on fallback")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_checkpoint_is_independent_of_summary_model(
    outcome: SummaryOutcome,
    summary_model: Option<&'static str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = responses::mount_response_handler(&server, move |request| {
        let body = request.body_json();
        if is_remote_checkpoint(&body) {
            return responses::sse_response(responses::sse(checkpoint_events()));
        }
        if !is_helper(&body) {
            return responses::sse_response(responses::sse(vec![responses::ev_completed(
                "ordinary-turn",
            )]));
        }

        match outcome {
            // A successful alternate response makes an incorrect retry observable as well
            // as showing up in the captured request list.
            SummaryOutcome::Primary => responses::sse_response(responses::sse(summary_events())),
            SummaryOutcome::Fallback | SummaryOutcome::RejectedHttp | SummaryOutcome::RejectedStream
                if body["model"] == "gpt-5.4" =>
            {
                responses::sse_response(responses::sse(summary_events()))
            }
            SummaryOutcome::Disabled | SummaryOutcome::Fallback | SummaryOutcome::Empty => {
                responses::sse_response(responses::sse(vec![responses::ev_completed("empty")]))
            }
            SummaryOutcome::RejectedHttp => ResponseTemplate::new(/*status*/ 400).set_body_json(
                json!({"error": {"code": "invalid_prompt", "type": "invalid_request", "message": REJECTION}}),
            ),
            SummaryOutcome::RejectedStream => responses::sse_response(responses::sse_failed(
                "rejected",
                "invalid_prompt",
                REJECTION,
            )),
        }
    })
    .await;
    let test = handoff_test()
        .with_config(move |config| {
            // Keep the shared builder's default intact for the disabled case.
            if !matches!(outcome, SummaryOutcome::Disabled) {
                config.remote_compaction_handoff_enabled = true;
            }
            config.remote_compaction_handoff_visible_only = false;
            config.remote_compaction_handoff_model = summary_model.map(str::to_string);
            // A prompt override alone does not opt in to reconciliation.
            config.remote_compaction_reconciliation_prompt = Some(RECONCILIATION_PROMPT.into());
            if matches!(
                outcome,
                SummaryOutcome::Empty
                    | SummaryOutcome::RejectedHttp
                    | SummaryOutcome::RejectedStream
            ) {
                config.remote_compaction_reconcile = true;
            }
        })
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(test.session_configured.model, "gpt-5.5");
    test.submit_text_turn(SEED).await?;
    test.codex.submit(Op::Compact).await?;
    let (compaction, installed) = timeout(WAIT, async {
        loop {
            let event = test.codex.next_event().await?;
            if let EventMsg::ItemCompleted(event) = event.msg
                && let TurnItem::ContextCompaction(item) = event.item
            {
                break Ok::<_, anyhow::Error>((event.turn_id, item));
            }
        }
    })
    .await
    .context("authoritative compaction did not complete")??;
    // Installation and presentation do not imply that the manual compact turn has finished.
    // Its terminal event and the late summary can arrive in either order.
    let installed_id = installed.id.clone();
    let mut final_item = (!installed.summary_pending).then_some(installed);
    timeout(WAIT, async {
        let mut compact_turn_finished = false;
        while !compact_turn_finished || final_item.is_none() {
            match test.codex.next_event().await?.msg {
                EventMsg::TurnComplete(terminal) if terminal.turn_id == compaction => {
                    assert_eq!(terminal.error, None);
                    compact_turn_finished = true;
                }
                EventMsg::ContextCompactionSummaryUpdated(update) => {
                    assert_eq!(
                        (&update.turn_id, &update.item.id),
                        (&compaction, &installed_id)
                    );
                    assert!(final_item.replace(update.item).is_none());
                }
                _ => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("manual compact turn and its display summary must finish")??;
    let final_item = final_item.context("final compaction presentation")?;
    assert!(!final_item.summary_pending);
    assert_eq!(final_item.message, None);
    assert_eq!(
        final_item.summary.as_deref(),
        matches!(outcome, SummaryOutcome::Primary | SummaryOutcome::Fallback).then_some(SUMMARY),
    );
    match outcome {
        SummaryOutcome::RejectedHttp | SummaryOutcome::RejectedStream => {
            let error = final_item
                .decode_error
                .as_deref()
                .context("display result reports the rejected summary request")?;
            assert!(
                error.contains("summary request was not accepted"),
                "expected a safe rejection message: {error}"
            );
            assert!(
                !error.contains(REJECTION),
                "provider details must stay private"
            );
        }
        SummaryOutcome::Empty => assert!(final_item.decode_error.is_some()),
        SummaryOutcome::Disabled | SummaryOutcome::Primary | SummaryOutcome::Fallback => {
            assert_eq!(final_item.decode_error, None);
        }
    }

    submit_followup(&test.codex, FOLLOWUP).await?;
    test.codex.shutdown_and_wait().await?;
    let requests = requests.requests();
    let helpers = requests
        .iter()
        .map(responses::ResponsesRequest::body_json)
        .filter(is_helper)
        .map(|body| {
            // The seed turn has no assistant reply. Its actionable request must stay in history.
            assert_default_summary_request(&body, "developer");
            assert!(body.to_string().contains(SEED));
            body["model"].as_str().expect("helper model").to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        helpers,
        match outcome {
            SummaryOutcome::Disabled => Vec::new(),
            SummaryOutcome::Primary => vec![summary_model.unwrap_or("gpt-5.5")],
            SummaryOutcome::Fallback | SummaryOutcome::Empty => vec!["gpt-5.5", "gpt-5.4"],
            SummaryOutcome::RejectedHttp | SummaryOutcome::RejectedStream => vec!["gpt-5.5"],
        },
    );
    assert_eq!(requests.len(), 3 + helpers.len());
    let followup = requests
        .iter()
        .find(|request| request.body_contains_text(FOLLOWUP))
        .context("follow-up request")?;
    assert_checkpoint_input(&followup.body_json());
    Ok(())
}

#[test_case(true; "incremental declarations")]
#[test_case(false; "request prefix declarations")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summary_uses_the_prepared_remote_compaction_input(incremental: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const BASE: &str = "Matched input base instructions";
    const DEVELOPER: &str = "Matched input developer instructions";
    const COMMENTARY: &str = "Matched input commentary";
    const SUFFIX: &str = "Work completed after the first checkpoint";
    const NEXT_CHECKPOINT: &str = "REPLACEMENT_CHECKPOINT";
    const PLAN_CALL: &str = "matched-plan";

    let server = responses::start_mock_server().await;
    let requests = responses::mount_response_handler(&server, |request| {
        let body = request.body_json();
        let events = if is_helper(&body) {
            summary_events()
        } else if is_remote_checkpoint(&body) {
            if request.body_contains_text(SUFFIX) {
                vec![
                    json!({
                        "type": "response.output_item.done",
                        "item": {"type": "compaction", "encrypted_content": NEXT_CHECKPOINT},
                    }),
                    responses::ev_completed("next-checkpoint"),
                ]
            } else {
                checkpoint_events()
            }
        } else if request.body_contains_text(SUFFIX)
            && request.function_call_output_text(PLAN_CALL).is_none()
        {
            let mut commentary = responses::ev_assistant_message("commentary", COMMENTARY);
            commentary["item"]["phase"] = json!("commentary");
            vec![
                commentary,
                responses::ev_function_call(
                    PLAN_CALL,
                    "update_plan",
                    r#"{"plan":[{"step":"Review the update","status":"completed"}]}"#,
                ),
                responses::ev_completed("plan"),
            ]
        } else {
            vec![
                responses::ev_assistant_message("answer", ANSWER),
                responses::ev_completed("ordinary"),
            ]
        };
        responses::sse_response(responses::sse(events))
    })
    .await;
    let test = handoff_test()
        .with_model_info_override("gpt-5.5", |model| {
            model.supports_reasoning_effort_updates = true;
            model.use_responses_lite = true;
        })
        .with_config(move |config| {
            config.remote_compaction_handoff_enabled = true;
            config.remote_compaction_handoff_visible_only = false;
            config.compact_prompt = Some(SUMMARY_PROMPT.into());
            config.base_instructions = Some(BASE.into());
            config.base_instructions_provenance =
                Some(codex_protocol::models::BaseInstructionsProvenance::Custom);
            config.developer_instructions = Some(DEVELOPER.into());
            config.update_plan_enabled = true;
            config
                .web_search_mode
                .set(WebSearchMode::Disabled)
                .expect("exclude hosted web search from the shared prefix");
            if incremental {
                config.features.enable(Feature::IncrementalTools)
            } else {
                config.features.disable(Feature::IncrementalTools)
            }
            .expect("select tool declaration placement");
        })
        .build_with_auto_env(&server)
        .await?;
    for prompt in [SEED, SUFFIX] {
        submit_followup(&test.codex, prompt).await?;
        test.codex.submit(Op::Compact).await?;
        // The terminal event and display update can arrive in either order.
        timeout(WAIT, async {
            let (mut finished, mut summarized) = (false, false);
            while !finished || !summarized {
                match test.codex.next_event().await?.msg {
                    EventMsg::TurnComplete(terminal) => {
                        assert_eq!(terminal.error, None);
                        finished = true;
                    }
                    EventMsg::ContextCompactionSummaryUpdated(update) => {
                        assert_eq!(update.item.summary.as_deref(), Some(SUMMARY));
                        summarized = true;
                    }
                    _ => {}
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
    }
    test.codex.shutdown_and_wait().await?;

    let requests = requests.requests();
    assert_eq!(requests.len(), 7);
    let checkpoint = requests
        .iter()
        .find(|request| {
            request.body_contains_text(SUFFIX) && is_remote_checkpoint(&request.body_json())
        })
        .context("second checkpoint request")?;
    let summary = requests
        .iter()
        .find(|request| request.body_contains_text(SUFFIX) && is_helper(&request.body_json()))
        .context("summary request using the second checkpoint input")?;
    let remote_body = checkpoint.body_json();
    let summary_body = summary.body_json();
    assert_eq!(summary_body["model"], remote_body["model"]);
    assert_ne!(
        summary_body["client_metadata"]["thread_id"],
        remote_body["client_metadata"]["thread_id"]
    );
    assert_final_summary_request(&summary_body, "developer", SUMMARY_PROMPT);
    let session_id = checkpoint.header("session-id").context("parent session")?;
    assert_eq!(summary.header("session-id"), Some(session_id));
    assert_eq!(
        summary_body.get("prompt_cache_key"),
        remote_body.get("prompt_cache_key")
    );
    assert_ne!(summary.header("thread-id"), checkpoint.header("thread-id"));
    assert!(
        summary_body
            .get("tools")
            .is_none_or(|tools| tools == &json!([]))
    );
    assert!(!checkpoint.inputs_of_type("additional_tools").is_empty());
    assert!(checkpoint.has_function_call(PLAN_CALL));
    assert_eq!(
        checkpoint.function_call_output_text(PLAN_CALL).as_deref(),
        Some("Plan updated")
    );
    assert!(
        checkpoint.inputs_of_type("message").iter().any(|item| {
            item["phase"] == "commentary" && item["content"][0]["text"] == COMMENTARY
        })
    );
    for sentinel in [BASE, DEVELOPER, CHECKPOINT, SUFFIX] {
        assert!(checkpoint.body_contains_text(sentinel), "{sentinel}");
    }
    let mut actual = summary.input();
    actual.pop().context("summary prompt")?;
    let mut expected = checkpoint.input();
    assert_eq!(
        expected.pop().context("remote trigger")?["type"],
        "compaction_trigger"
    );
    assert_eq!(actual, expected);
    Ok(())
}

#[derive(Clone, Copy)]
enum ReconciliationOutcome {
    Compared,
    Rejected,
    CheckpointRejected,
}

#[test_case(ReconciliationOutcome::Compared; "report is published once without blocking Main")]
#[test_case(ReconciliationOutcome::Rejected; "provider rejection preserves the original summary")]
#[test_case(ReconciliationOutcome::CheckpointRejected; "no reconciliation without an accepted checkpoint")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciliation_is_isolated_from_main(outcome: ReconciliationOutcome) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const REPORT: &str = "The accepted checkpoint agrees with the handoff.";
    const UNAVAILABLE: &str = "Checkpoint comparison unavailable.";
    const BEFORE_RECONCILIATION: &str = "Main continues before reconciliation";
    const DURING_RECONCILIATION: &str = "Main continues during reconciliation";

    let (stream, _) = start_streaming_sse_server(Vec::new()).await;
    let checkpoint_rejected = matches!(outcome, ReconciliationOutcome::CheckpointRejected);
    let (release_checkpoint, checkpoint_gate) = oneshot::channel();
    let mut checkpoint = stream
        .mount_response(
            |request| is_remote_checkpoint(&request.body_json()),
            vec![StreamingSseChunk {
                gate: Some(checkpoint_gate),
                body: if checkpoint_rejected {
                    responses::sse_failed("checkpoint-rejected", "invalid_prompt", REJECTION)
                } else {
                    responses::sse(checkpoint_events())
                },
            }],
        )
        .await;
    let (release_summary, summary_gate) = oneshot::channel();
    let mut summary = stream
        .mount_response(
            |request| is_helper(&request.body_json()) && request.body_contains_text(SUMMARY_PROMPT),
            vec![StreamingSseChunk {
                gate: Some(summary_gate),
                body: responses::sse(summary_events()),
            }],
        )
        .await;
    let (release_reconciliation, reconciliation_gate) = oneshot::channel();
    let mut reconciliation = stream
        .mount_response(
            |request| {
                is_helper(&request.body_json()) && request.body_contains_text(RECONCILIATION_PROMPT)
            },
            vec![StreamingSseChunk {
                gate: Some(reconciliation_gate),
                body: match outcome {
                    ReconciliationOutcome::Compared | ReconciliationOutcome::CheckpointRejected => {
                        responses::sse(vec![
                            responses::ev_assistant_message("report", REPORT),
                            responses::ev_completed("report"),
                        ])
                    }
                    ReconciliationOutcome::Rejected => {
                        responses::sse_failed("report-rejected", "invalid_prompt", REJECTION)
                    }
                },
            }],
        )
        .await;
    let main_response = |prompt: &'static str| {
        stream.mount_response(
            move |request| {
                let body = request.body_json();
                !is_remote_checkpoint(&body)
                    && !is_helper(&body)
                    && request.body_contains_text(prompt)
            },
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![responses::ev_completed("main")]),
            }],
        )
    };
    let mut seed = main_response(SEED).await;
    let mut before = main_response(BEFORE_RECONCILIATION).await;
    let mut during = main_response(DURING_RECONCILIATION).await;
    let mut after = main_response(FOLLOWUP).await;
    let config_server = responses::start_mock_server().await;
    let base_url = format!("{}/v1", stream.uri());
    let test = handoff_test()
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config.remote_compaction_handoff_enabled = true;
            config.remote_compaction_handoff_visible_only = false;
            config.remote_compaction_handoff_model = Some("gpt-5.4".into());
            config.compact_prompt = Some(SUMMARY_PROMPT.into());
            config.remote_compaction_reconcile = true;
            config.remote_compaction_reconciliation_prompt = Some(RECONCILIATION_PROMPT.into());
        })
        .build_with_auto_env(&config_server)
        .await?;
    let rollout_path = test.codex.rollout_path().context("persisted rollout")?;
    submit_followup(&test.codex, SEED).await?;
    let seed_body = timeout(WAIT, seed.wait_for_request()).await?.body_json();
    test.codex.submit(Op::Compact).await?;
    let (checkpoint_request, summary_request) = timeout(WAIT, async {
        tokio::join!(checkpoint.wait_for_request(), summary.wait_for_request())
    })
    .await?;
    let summary_body = summary_request.body_json();
    assert_eq!(summary_body["model"], "gpt-5.4");
    let release_summary = if checkpoint_rejected {
        release_summary.send(()).expect("summary gate is active");
        timeout(WAIT, summary.wait_for_completion()).await?;
        None
    } else {
        Some(release_summary)
    };
    release_checkpoint
        .send(())
        .expect("checkpoint gate is active");
    let installed = timeout(WAIT, async {
        let mut installed = None;
        loop {
            match test.codex.next_event().await?.msg {
                EventMsg::ItemCompleted(event)
                    if matches!(&event.item, TurnItem::ContextCompaction(_)) =>
                {
                    assert!(installed.replace(event).is_none());
                }
                EventMsg::ContextCompactionSummaryUpdated(_) => {
                    anyhow::bail!("unexpected summary update before reconciliation");
                }
                EventMsg::TurnComplete(terminal) => {
                    assert_eq!(terminal.error.is_some(), checkpoint_rejected);
                    break Ok::<_, anyhow::Error>(installed);
                }
                _ => {}
            }
        }
    })
    .await??;
    if checkpoint_rejected {
        assert!(installed.is_none());
        timeout(WAIT, test.codex.shutdown_and_wait()).await??;
        assert_eq!(stream.requests().await.len(), 3);
        stream.shutdown().await;
        return Ok(());
    }

    let installed = installed.context("accepted checkpoint completed the compaction item")?;
    let TurnItem::ContextCompaction(item) = &installed.item else {
        unreachable!("matched compaction completion");
    };
    assert!(item.summary_pending && item.summary.is_none());
    submit_followup(&test.codex, BEFORE_RECONCILIATION).await?;
    assert_checkpoint_input(&timeout(WAIT, before.wait_for_request()).await?.body_json());
    assert_eq!(
        stream.requests().await.len(),
        4,
        "summary response is still held"
    );
    release_summary
        .context("summary gate not yet released")?
        .send(())
        .expect("summary gate is active");

    let request = timeout(WAIT, reconciliation.wait_for_request()).await?;
    let body = request.body_json();
    assert_final_summary_request(&body, "user", RECONCILIATION_PROMPT);
    assert_eq!(body["model"], checkpoint_request.body_json()["model"]);
    assert!(body.get("tools").is_none_or(|tools| tools == &json!([])));
    let input = body["input"].as_array().context("reconciliation input")?;
    let [accepted_prefix @ .., original_summary, _] = input.as_slice() else {
        anyhow::bail!("missing original summary and reconciliation task");
    };
    assert_eq!(
        (
            &original_summary["type"],
            &original_summary["role"],
            &original_summary["content"]
        ),
        (
            &json!("message"),
            &json!("user"),
            &json!([{"type": "input_text", "text": SUMMARY}])
        )
    );
    assert_eq!(
        accepted_prefix
            .iter()
            .filter(|item| item["type"] == "compaction")
            .map(|item| item["encrypted_content"].as_str())
            .collect::<Vec<_>>(),
        [Some(CHECKPOINT)]
    );
    assert!(!input.iter().any(|item| matches!(
        item["type"].as_str(),
        Some("additional_tools" | "compaction_trigger" | "function_call" | "function_call_output")
    )));
    let id = body["client_metadata"]["thread_id"]
        .as_str()
        .context("reconciler thread id")?;
    for other in [&seed_body, &summary_body] {
        assert_ne!(Some(id), other["client_metadata"]["thread_id"].as_str());
    }
    for omitted in [SUMMARY_PROMPT, BEFORE_RECONCILIATION] {
        assert!(!request.body_contains_text(omitted), "{omitted}");
    }

    submit_followup(&test.codex, DURING_RECONCILIATION).await?;
    let request = timeout(WAIT, during.wait_for_request()).await?;
    assert_checkpoint_input(&request.body_json());
    assert!(!request.body_contains_text(RECONCILIATION_PROMPT));
    release_reconciliation
        .send(())
        .expect("reconciliation gate is active");
    let EventMsg::ContextCompactionSummaryUpdated(update) = wait_for_event_with_timeout(
        &test.codex,
        |event| matches!(event, EventMsg::ContextCompactionSummaryUpdated(_)),
        WAIT,
    )
    .await
    else {
        unreachable!("waited for the single reconciliation update");
    };
    let report = match outcome {
        ReconciliationOutcome::Compared => REPORT,
        ReconciliationOutcome::Rejected => UNAVAILABLE,
        ReconciliationOutcome::CheckpointRejected => unreachable!("checkpoint accepted"),
    };
    let expected_summary = format!("{SUMMARY}\n\n## Checkpoint reconciliation\n\n{report}");
    assert_eq!(
        (
            &update.turn_id,
            &update.item.id,
            update.item.summary_pending,
            update.item.summary.as_deref(),
            update.item.decode_error.as_deref()
        ),
        (
            &installed.turn_id,
            &item.id,
            false,
            Some(expected_summary.as_str()),
            None
        )
    );

    submit_followup(&test.codex, FOLLOWUP).await?;
    let request = timeout(WAIT, after.wait_for_request()).await?;
    assert_checkpoint_input(&request.body_json());
    for omitted in [RECONCILIATION_PROMPT, REPORT, UNAVAILABLE, REJECTION] {
        assert!(!request.body_contains_text(omitted), "{omitted}");
    }
    timeout(WAIT, test.codex.shutdown_and_wait()).await??;
    let (history, _, _) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
    let updates = history
        .iter()
        .filter_map(|record| match record {
            RolloutItem::EventMsg {
                event: EventMsg::ContextCompactionSummaryUpdated(update),
                ..
            } => Some(serde_json::to_value(update)),
            _ => None,
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(updates, [serde_json::to_value(&update)?]);
    assert!(!serde_json::to_string(&history)?.contains(REJECTION));
    assert_eq!(stream.requests().await.len(), 7);
    stream.shutdown().await;
    Ok(())
}

#[derive(Clone, Copy)]
enum RemoteOutcome {
    Installed,
    InstalledThenShutdown,
    Rejected,
    Interrupted,
}

#[test_case(RemoteOutcome::Installed; "late summary patches the durable item without blocking continued work")]
#[test_case(RemoteOutcome::InstalledThenShutdown; "shutdown cancels pending summary without reverting checkpoint")]
#[test_case(RemoteOutcome::Rejected; "remote failure never publishes the successful local result")]
#[test_case(RemoteOutcome::Interrupted; "interrupt cancels both in-flight paths without fallback")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_and_local_compaction_run_concurrently(outcome: RemoteOutcome) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (stream, _) = start_streaming_sse_server(Vec::new()).await;
    let (release_remote, remote_gate) = oneshot::channel();
    let (release_summary, summary_gate) = oneshot::channel();
    let mut release_summary = Some(release_summary);
    let mut remote = stream
        .mount_response(
            |request| is_remote_checkpoint(&request.body_json()),
            vec![StreamingSseChunk {
                gate: Some(remote_gate),
                body: if matches!(outcome, RemoteOutcome::Rejected) {
                    responses::sse_failed("remote-rejected", "invalid_prompt", REJECTION)
                } else {
                    responses::sse(checkpoint_events())
                },
            }],
        )
        .await;
    let mut helper = stream
        .mount_response(
            |request| is_helper(&request.body_json()),
            vec![StreamingSseChunk {
                gate: Some(summary_gate),
                body: responses::sse(summary_events()),
            }],
        )
        .await;
    let mut seed = stream
        .mount_response(
            |request| {
                request
                    .message_input_texts("user")
                    .iter()
                    .any(|text| text == SEED)
            },
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![
                    responses::ev_assistant_message("seed", ANSWER),
                    responses::ev_completed("seed"),
                ]),
            }],
        )
        .await;
    let mut followup = stream
        .mount_response(
            |request| {
                request
                    .message_input_texts("user")
                    .iter()
                    .any(|text| text == FOLLOWUP)
            },
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![responses::ev_completed("followup")]),
            }],
        )
        .await;
    let config_server = responses::start_mock_server().await;
    let base_url = format!("{}/v1", stream.uri());
    let test = handoff_test()
        .with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "additional_developer_instructions = \"PARENT_MANAGED_INSTRUCTIONS\"",
            ),
        )
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config.remote_compaction_handoff_enabled = true;
            config.remote_compaction_handoff_model = Some("gpt-5.5".into());
            config.compact_prompt = Some(SUMMARY_PROMPT.into());
            config.base_instructions = Some("PARENT_BASE_INSTRUCTIONS".into());
            config.base_instructions_provenance =
                Some(codex_protocol::models::BaseInstructionsProvenance::Custom);
            for feature in [
                Feature::RetainClientDeveloperMessages,
                Feature::CurrentTimeReminder,
                Feature::ReasoningEffortOverride,
            ] {
                config
                    .features
                    .enable(feature)
                    .expect("enable test feature");
            }
            config.current_time_reminder = Some(CurrentTimeReminderConfig {
                reminder_interval_seconds: 0,
                ..Default::default()
            });
            config.model_reasoning_effort = Some(ReasoningEffort::Medium);
            config.rollout_budget = Some(RolloutBudgetConfig {
                enforce_limit: true,
                limit_budget: 1_000_000.0,
                reminder_at_context_start: true,
                reminder_at_remaining_tokens: vec![500_000],
                sampling_token_weight: 1.0,
                prefill_token_weight: 1.0,
            });
        })
        .build_with_auto_env(&config_server)
        .await?;
    test.codex
        .inject_response_items(vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "developer".into(),
            content: vec![ContentItem::InputText {
                text: INVENTORY.into(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }])
        .await?;
    test.submit_turn(SEED).await?;
    let seed_request = timeout(WAIT, seed.wait_for_request()).await?;
    assert!(seed_request.body_contains_text("PARENT_MANAGED_INSTRUCTIONS"));
    assert!(seed_request.body_contains_text("<current_time_reminder>"));
    assert!(seed_request.body_contains_text("<rollout_budget>"));
    assert!(
        seed_request.body_json()["input"]
            .as_array()
            .context("seed input")?
            .iter()
            .any(|item| item["type"] == "configuration_update")
    );

    test.codex.submit(Op::Compact).await?;
    // Both requests must be accepted while neither response has been released.
    let (_remote_request, helper_request) = timeout(WAIT, async {
        tokio::join!(remote.wait_for_request(), helper.wait_for_request())
    })
    .await
    .context("both compactors must send requests before remote inference finishes")?;
    let helper_body = helper_request.body_json();
    let helper_input = helper_body["input"].as_array().context("summary input")?;
    assert_eq!(
        helper_request.message_input_texts("user"),
        [SEED, SUMMARY_PROMPT]
    );
    assert_final_summary_request(&helper_body, "user", SUMMARY_PROMPT);
    let assistant_text = helper_input
        .iter()
        .filter(|item| item["type"] == "message" && item["role"] == "assistant")
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(assistant_text, vec![ANSWER]);
    for private_context in [
        CHECKPOINT,
        "PARENT_BASE_INSTRUCTIONS",
        "PARENT_MANAGED_INSTRUCTIONS",
        "<current_time_reminder>",
        "<rollout_budget>",
        "<skills_instructions>",
    ] {
        assert!(
            !helper_request.body_contains_text(private_context),
            "helper inherited {private_context}"
        );
    }
    assert!(
        helper_body.get("tools").is_none() || helper_body["tools"] == json!([]),
        "the summary worker must not be able to call tools"
    );
    assert!(!helper_input.iter().any(|item| matches!(
        item["type"].as_str(),
        Some("additional_tools" | "compaction" | "compaction_trigger" | "configuration_update")
    )));

    let rollout_path = test.codex.rollout_path().context("persisted rollout")?;
    if matches!(outcome, RemoteOutcome::Rejected) {
        release_summary
            .take()
            .expect("summary gate not yet released")
            .send(())
            .expect("summary gate is active");
        timeout(WAIT, helper.wait_for_completion()).await?;
        release_remote.send(()).expect("remote gate is active");
    } else if matches!(outcome, RemoteOutcome::Interrupted) {
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
        )
        .await?;
        test.codex.submit(Op::Interrupt).await?;
    } else {
        release_remote.send(()).expect("remote gate is active");
    }

    // Drain both lifecycle and presentation events so the failure assertions cannot
    // pass after accidentally consuming an unexpected completion.
    let (started, installed) = timeout(WAIT, async {
        let mut started = None;
        let mut installed = None;
        loop {
            let event = test.codex.next_event().await?;
            match event.msg {
                EventMsg::ItemStarted(item)
                    if matches!(item.item, TurnItem::ContextCompaction(_)) =>
                {
                    started = Some(item);
                }
                EventMsg::ItemCompleted(item)
                    if matches!(item.item, TurnItem::ContextCompaction(_)) =>
                {
                    assert!(installed.replace(item).is_none());
                }
                EventMsg::ContextCompactionSummaryUpdated(_) => {
                    anyhow::bail!("summary cannot be published before the remote outcome");
                }
                EventMsg::TurnComplete(terminal) => {
                    assert!(!matches!(outcome, RemoteOutcome::Interrupted));
                    assert_eq!(
                        terminal.error.is_some(),
                        matches!(outcome, RemoteOutcome::Rejected)
                    );
                    break Ok::<_, anyhow::Error>((started, installed));
                }
                EventMsg::TurnAborted(_) => {
                    assert!(matches!(outcome, RemoteOutcome::Interrupted));
                    break Ok((started, installed));
                }
                _ => {}
            }
        }
    })
    .await
    .context("compaction must finish without waiting for local display output")??;

    if matches!(
        outcome,
        RemoteOutcome::Rejected | RemoteOutcome::Interrupted
    ) {
        assert!(
            installed.is_none(),
            "only a remote checkpoint can finish the item"
        );
        timeout(WAIT, submit_followup(&test.codex, FOLLOWUP)).await??;
        let request = timeout(WAIT, followup.wait_for_request()).await?;
        assert!(request.body_contains_text(SEED));
        assert!(request.body_contains_text(ANSWER));
        assert!(!request.body_contains_text(CHECKPOINT));
        assert!(!request.body_contains_text(SUMMARY));
        if matches!(outcome, RemoteOutcome::Interrupted) {
            let body = request.body_json();
            let seed_body = seed_request.body_json();
            let original_pin = &seed_body["reasoning"]["effort"];
            assert_eq!(original_pin.as_str(), Some("medium"));
            // A cancelled checkpoint keeps the request-level pin. The new setting
            // must still reach the model as a trusted in-window configuration update.
            assert_eq!(&body["reasoning"]["effort"], original_pin);
            let last_update = body["input"]
                .as_array()
                .context("follow-up input")?
                .iter()
                .rfind(|item| item["type"] == "configuration_update")
                .context("follow-up reasoning configuration")?;
            assert_eq!(
                last_update["reasoning"]["effort"],
                serde_json::to_value(ReasoningEffort::High)?
            );
        }
        timeout(WAIT, test.codex.shutdown_and_wait()).await??;
        let (history, _, _) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
        assert!(!history.iter().any(|item| matches!(
            item,
            RolloutItem::Compacted(_)
                | RolloutItem::EventMsg {
                    event: EventMsg::ContextCompactionSummaryUpdated(_),
                    ..
                }
        )));
        assert!(!serde_json::to_string(&history)?.contains(SUMMARY));
        assert_eq!(stream.requests().await.len(), 4, "no helper retry");
        stream.shutdown().await;
        return Ok(());
    }

    let started = started.context("compaction item start")?;
    let installed = installed.context("remote checkpoint completes the compaction item")?;
    let TurnItem::ContextCompaction(item) = &installed.item else {
        unreachable!("collected compaction item");
    };
    assert_eq!(
        (&installed.turn_id, installed.item.id()),
        (&started.turn_id, started.item.id())
    );
    assert_eq!(
        (
            item.summary_pending,
            item.summary.as_deref(),
            item.message.as_deref(),
            item.decode_error.as_deref(),
            item.available_skills.as_slice(),
        ),
        (true, None, None, None, &["retained".to_string()][..]),
    );

    // The local summary response is still held; the parent must accept and finish a new turn.
    timeout(WAIT, submit_followup(&test.codex, FOLLOWUP)).await??;
    let request = timeout(WAIT, followup.wait_for_request()).await?;
    assert_checkpoint_input(&request.body_json());
    assert!(request.body_contains_text("<skills_instructions>"));

    let environments = test.codex.environment_selections().await;
    let release_summary = release_summary.context("summary gate not yet released")?;
    let update = if matches!(outcome, RemoteOutcome::InstalledThenShutdown) {
        // Keep the worker's response held until the session acknowledges shutdown.
        timeout(WAIT, test.codex.shutdown_and_wait()).await??;
        drop(release_summary);
        None
    } else {
        release_summary.send(()).expect("summary gate is active");
        let EventMsg::ContextCompactionSummaryUpdated(update) = wait_for_event_with_timeout(
            &test.codex,
            |event| matches!(event, EventMsg::ContextCompactionSummaryUpdated(_)),
            WAIT,
        )
        .await
        else {
            unreachable!("waited for display update");
        };
        Some(update)
    };
    if update.is_some() {
        timeout(WAIT, test.codex.shutdown_and_wait()).await??;
    }
    assert_eq!(stream.requests().await.len(), 4);
    let (history, _, _) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
    let mut checkpoint_count = 0;
    let mut compaction_completions = Vec::new();
    let mut updates = Vec::new();
    for record in &history {
        match record {
            RolloutItem::Compacted(checkpoint) => {
                checkpoint_count += 1;
                let replacement = checkpoint
                    .replacement_history
                    .as_ref()
                    .context("durable canonical replacement")?;
                assert!(replacement.iter().any(|envelope| matches!(
                    &envelope.item, ResponseItem::Compaction { encrypted_content, id: Some(_), .. }
                        if encrypted_content == CHECKPOINT
                )));
                assert!(!serde_json::to_string(checkpoint)?.contains(SUMMARY));
            }
            RolloutItem::EventMsg {
                event: EventMsg::ContextCompactionSummaryUpdated(update),
                ..
            } => updates.push(update),
            RolloutItem::EventMsg {
                event: EventMsg::ItemCompleted(event),
                ..
            } if matches!(event.item, TurnItem::ContextCompaction(_)) => {
                compaction_completions.push(serde_json::to_value(event)?);
            }
            RolloutItem::EventMsg {
                event: EventMsg::ContextCompactionStatus(_),
                ..
            } => anyhow::bail!("transient compaction status was persisted"),
            _ => {}
        }
    }
    assert_eq!(checkpoint_count, 1);
    assert_eq!(
        compaction_completions,
        vec![serde_json::to_value(&installed)?]
    );
    let [durable_update] = updates.as_slice() else {
        anyhow::bail!("expected exactly one durable presentation update: {updates:?}");
    };
    if let Some(update) = &update {
        assert_eq!(
            serde_json::to_value(durable_update)?,
            serde_json::to_value(update)?
        );
    }
    assert_eq!(
        (
            &durable_update.turn_id,
            &durable_update.item.id,
            durable_update.started_at_ms,
            durable_update.completed_at_ms,
        ),
        (
            &installed.turn_id,
            &item.id,
            installed.started_at_ms,
            installed.completed_at_ms,
        )
    );
    assert_eq!(
        (
            durable_update.item.summary_pending,
            durable_update.item.summary.as_deref(),
            durable_update.item.message.as_deref(),
            durable_update.item.decode_error.as_deref(),
            &durable_update.item.available_skills,
        ),
        (
            false,
            update.is_some().then_some(SUMMARY),
            None,
            None,
            &item.available_skills
        ),
    );
    assert_eq!(
        serde_json::to_string(&history)?.matches(SUMMARY).count(),
        usize::from(update.is_some())
    );

    // Reconstruct from durable history and verify that only the remote checkpoint is sent.
    let mut cold = stream
        .mount_response(
            |request| {
                request
                    .message_input_texts("user")
                    .iter()
                    .any(|text| text == "cold followup")
            },
            vec![StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![responses::ev_completed("cold")]),
            }],
        )
        .await;
    let resumed = test
        .thread_manager
        .start_thread(StartThreadOptions {
            environments: Some(
                environments
                    .into_iter()
                    .map(TurnEnvironmentSelection::into_request)
                    .collect(),
            ),
            initial_history: InitialHistory::Resumed(ResumedHistory {
                conversation_id: test.session_configured.thread_id,
                history_revision: None,
                history: Arc::new(history),
                rollout_path: Some(rollout_path),
            }),
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    submit_followup(&resumed.thread, "cold followup").await?;
    assert_checkpoint_input(&timeout(WAIT, cold.wait_for_request()).await?.body_json());
    resumed.thread.shutdown_and_wait().await?;
    stream.shutdown().await;
    Ok(())
}

async fn run_private_user_shell(test: &TestCodex, name: &str, output: &str) -> Result<()> {
    // User shell runs on the app host even when model-run tools use a remote executor.
    tokio::fs::write(test.cwd_path().join(name), output).await?;
    test.codex
        .submit(Op::RunUserShellCommand {
            command: format!("cat {name}"),
            timeout_ms: None,
            response_handling: UserShellCommandResponseHandling {
                final_delivery: UserShellCommandFinalDelivery::PresentationOnly,
                queue_command: false,
            },
        })
        .await?;
    let EventMsg::ItemCompleted(event) = wait_for_event_with_timeout(
        &test.codex,
        |event| {
            matches!(event, EventMsg::ItemCompleted(event)
                if matches!(&event.item, TurnItem::CommandExecution(command)
                    if command.source == ExecCommandSource::UserShell))
        },
        WAIT,
    )
    .await
    else {
        unreachable!("waited for the visible user shell result");
    };
    let TurnItem::CommandExecution(command) = event.item else {
        unreachable!("matched a completed user shell command");
    };
    assert_eq!(
        (
            command.exit_code,
            command
                .user_shell_response_handling
                .map(|handling| handling.final_delivery),
        ),
        (
            Some(0),
            Some(UserShellCommandFinalDelivery::PresentationOnly)
        )
    );
    assert!(command.command.iter().any(|arg| arg.contains(name)));
    assert!(
        command
            .aggregated_output
            .as_deref()
            .is_some_and(|text| text.contains(output))
    );
    test.codex.ensure_rollout_materialized().await;
    test.codex.flush_rollout().await?;
    Ok(())
}

async fn cold_resume_activity_thread(test: &TestCodex) -> Result<NewThread> {
    let rollout_path = test.codex.rollout_path().context("persisted rollout")?;
    let thread_id = test.session_configured.thread_id;
    let shutdown = test.thread_manager.shutdown_all_threads_bounded(WAIT).await;
    assert!(shutdown.submit_failed.is_empty() && shutdown.timed_out.is_empty());
    assert!(shutdown.completed.contains(&thread_id));
    let history = test
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id,
            include_archived: false,
        })
        .await?;
    Ok(test
        .thread_manager
        .resume_thread_with_history(
            test.config.clone(),
            InitialHistory::Resumed(ResumedHistory {
                conversation_id: thread_id,
                history_revision: history.revision,
                history: Arc::new(history.items),
                rollout_path: Some(rollout_path),
            }),
            test.thread_manager.auth_manager(),
            /*parent_trace*/ None,
            Default::default(),
        )
        .await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summary_includes_visible_activity_only_through_the_checkpoint_boundary() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "basic PowerShell execution through Wine exec is not passing yet"
    );
    const PRIOR_COMMAND: &str = "cat previously-checked.txt";
    const PRIOR_OUTPUT: &str = "Verified the release manifest";
    const NEXT_COMMAND: &str = "cat checked-after-capture.txt";
    const NEXT_OUTPUT: &str = "Verified the new manifest after the cutoff";
    const NEXT_PROMPT: &str = "Check the newly generated release manifest";
    const CHILD_TASK: &str = "Private child assignment sentinel";
    const CHILD_RESULT: &str = "Subagent confirmed the signed build";
    const PRIVATE_REASONING: &str = "Private analysis sentinel";
    const PRIVATE_DEVELOPER: &str = "Private developer configuration sentinel";
    const RESTORED_SHELL_FILE: &str = "never-share-restored-path.txt";
    const RESTORED_SHELL_OUTPUT: &str = "Do not send this restored shell result to models";
    const LIVE_SHELL_FILE: &str = "never-share-live-path.txt";
    const LIVE_SHELL_OUTPUT: &str = "Do not send this live shell result to models";
    const ACTIVITY_SUMMARY: &str = "The manifest and signed build were verified";
    const RECOVERY: &str = "Recover the release work";

    let (stream, _) = start_streaming_sse_server(Vec::new()).await;
    let chunk = |events| StreamingSseChunk {
        gate: None,
        body: responses::sse(events),
    };
    let has_input = |text: &'static str| {
        move |request: &StreamingSseRequest| {
            request
                .message_input_texts("user")
                .iter()
                .any(|input| input == text)
        }
    };
    let has_output = |call_id: &'static str| {
        move |request: &StreamingSseRequest| {
            request.body_json()["input"]
                .as_array()
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item["type"] == "function_call_output" && item["call_id"] == call_id
                    })
                })
        }
    };
    let mut prior = stream
        .mount_response(
            has_output("prior-command"),
            vec![chunk(vec![
                responses::ev_function_call_with_namespace(
                    "spawn-reviewer",
                    "collaboration",
                    "spawn_agent",
                    &json!({
                        "task_name": "reviewer",
                        "fork_turns": "none",
                        "message": CHILD_TASK,
                    })
                    .to_string(),
                ),
                responses::ev_completed("spawn"),
            ])],
        )
        .await;
    stream
        .mount_response(
            has_output("spawn-reviewer"),
            vec![chunk(vec![
                responses::ev_assistant_message("parent-before-child", ANSWER),
                responses::ev_completed("parent-before-child"),
            ])],
        )
        .await;
    let (release_child, child_gate) = oneshot::channel();
    let mut child = stream
        .mount_response(
            |request| request.body_json()["client_metadata"]["x-openai-subagent"] == "collab_spawn",
            vec![StreamingSseChunk {
                gate: Some(child_gate),
                body: responses::sse(vec![
                    responses::ev_assistant_message("review", CHILD_RESULT),
                    responses::ev_completed("review"),
                ]),
            }],
        )
        .await;
    let mut wake = stream
        .mount_response(
            |request| {
                request.body_json()["input"]
                    .as_array()
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item["type"] == "agent_message"
                                && item.to_string().contains(CHILD_RESULT)
                        })
                    })
            },
            vec![chunk(vec![responses::ev_completed_with_tokens(
                "observed-child",
                /*total_tokens*/ 70_000,
            )])],
        )
        .await;
    let (release_remote, remote_gate) = oneshot::channel();
    let mut remote = stream
        .mount_response(
            |request| is_remote_checkpoint(&request.body_json()),
            vec![StreamingSseChunk {
                gate: Some(remote_gate),
                body: responses::sse(checkpoint_events()),
            }],
        )
        .await;
    let (release_summary, summary_gate) = oneshot::channel();
    let mut helper = stream
        .mount_response(
            |request| is_helper(&request.body_json()),
            vec![StreamingSseChunk {
                gate: Some(summary_gate),
                body: responses::sse(vec![
                    responses::ev_assistant_message("activity-summary", ACTIVITY_SUMMARY),
                    responses::ev_completed("activity-summary"),
                ]),
            }],
        )
        .await;
    let config_server = responses::start_mock_server().await;
    let base_url = format!("{}/v1", stream.uri());
    let mut test = handoff_test()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V2);
        })
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config.model_context_window = Some(100_000);
            config.model_auto_compact_token_limit = Some(90_000);
            config.model_post_turn_compact_threshold_percent = 0;
            config.async_compaction_threshold_percent = 50;
            config.remote_compaction_handoff_enabled = true;
            config.developer_instructions = Some(PRIVATE_DEVELOPER.into());
            config.multi_agent_v2.message_delivery = MultiAgentMessageDelivery::Plaintext;
            for feature in [
                Feature::AsyncCompaction,
                Feature::Collab,
                Feature::MultiAgentV2,
                Feature::WakeOnAgentMessages,
            ] {
                config
                    .features
                    .enable(feature)
                    .expect("enable test feature");
            }
            config
                .features
                .disable(Feature::TokenBudget)
                .expect("disable token budget");
        })
        .build_with_remote_and_local_env(&config_server)
        .await?;
    // The local attachment is for user-shell activity; model commands read
    // fixtures from the test executor's workspace.
    let command_environment_id = test
        .executor_environment()
        .selection()
        .environment_id
        .clone();
    stream
        .mount_response(
            has_input(SEED),
            vec![chunk(vec![
                responses::ev_reasoning_item("private", &[], &[PRIVATE_REASONING]),
                responses::ev_function_call(
                    "prior-command",
                    "exec_command",
                    &json!({"cmd": PRIOR_COMMAND, "environment_id": command_environment_id})
                        .to_string(),
                ),
                responses::ev_completed("command"),
            ])],
        )
        .await;
    super::user_shell_processes::select_local_user_shell_environment(&test).await?;
    run_private_user_shell(&test, RESTORED_SHELL_FILE, RESTORED_SHELL_OUTPUT).await?;
    // The restarted thread must honor the same disclosure policy as the live producer.
    let resumed = cold_resume_activity_thread(&test).await?;
    test.codex = resumed.thread;
    test.session_configured = resumed.session_configured;
    super::user_shell_processes::select_local_user_shell_environment(&test).await?;
    run_private_user_shell(&test, LIVE_SHELL_FILE, LIVE_SHELL_OUTPUT).await?;
    for (name, contents) in [
        ("previously-checked.txt", PRIOR_OUTPUT),
        ("checked-after-capture.txt", NEXT_OUTPUT),
    ] {
        test.fs()
            .write_file(
                &test.workspace_path_uri(name)?,
                contents.as_bytes().to_vec(),
                Default::default(),
                /*sandbox*/ None,
            )
            .await?;
    }
    test.submit_turn(SEED).await?;
    assert!(
        timeout(WAIT, prior.wait_for_request())
            .await?
            .body_contains_text(PRIOR_OUTPUT)
    );
    assert!(
        timeout(WAIT, child.wait_for_request())
            .await?
            .body_contains_text(CHILD_TASK)
    );
    release_child
        .send(())
        .expect("child response gate is active");
    timeout(WAIT, wake.wait_for_request()).await?;
    let mut visible_completion = false;
    wait_for_event_with_timeout(
        &test.codex,
        |event| {
            if let EventMsg::ItemCompleted(event) = event
                && let TurnItem::AgentMessage(message) = &event.item
                && message.sub_agent_completion.is_some()
                && message.content.iter().any(|content| {
                    let AgentMessageContent::Text { text } = content;
                    text.contains(CHILD_RESULT)
                })
            {
                visible_completion = true;
            }
            matches!(event, EventMsg::TurnComplete(_))
        },
        WAIT,
    )
    .await;
    assert!(
        visible_completion,
        "the native child result must be shown to the user"
    );
    let (_remote_request, helper_request) = timeout(WAIT, async {
        tokio::join!(remote.wait_for_request(), helper.wait_for_request())
    })
    .await
    .context("background compaction must capture the prior turn before later input")?;

    stream
        .mount_response(
            has_input(NEXT_PROMPT),
            vec![chunk(vec![
                responses::ev_function_call(
                    "later-command",
                    "exec_command",
                    &json!({"cmd": NEXT_COMMAND, "environment_id": command_environment_id})
                        .to_string(),
                ),
                responses::ev_completed("later-command"),
            ])],
        )
        .await;
    let mut later = stream
        .mount_response(
            has_output("later-command"),
            vec![chunk(vec![responses::ev_completed("later-done")])],
        )
        .await;
    // Both compaction responses are still held when the second real command finishes.
    timeout(WAIT, submit_followup(&test.codex, NEXT_PROMPT)).await??;
    assert!(
        timeout(WAIT, later.wait_for_request())
            .await?
            .body_contains_text(NEXT_OUTPUT)
    );
    let helper_body = helper_request.body_json();
    assert_default_summary_request(&helper_body, "user");
    let evidence = helper_body.to_string();
    for visible in [PRIOR_COMMAND, PRIOR_OUTPUT, CHILD_RESULT] {
        assert_eq!(
            evidence.matches(visible).count(),
            1,
            "{visible}: {evidence}"
        );
    }
    for omitted in [
        NEXT_COMMAND,
        NEXT_OUTPUT,
        NEXT_PROMPT,
        PRIVATE_REASONING,
        PRIVATE_DEVELOPER,
        CHILD_TASK,
        RESTORED_SHELL_FILE,
        RESTORED_SHELL_OUTPUT,
        LIVE_SHELL_FILE,
        LIVE_SHELL_OUTPUT,
        CHECKPOINT,
        "<subagent_notification>",
    ] {
        assert!(!evidence.contains(omitted), "{omitted}: {evidence}");
    }
    assert!(
        helper_body
            .get("tools")
            .is_none_or(|tools| tools == &json!([]))
    );
    let input = helper_body["input"].as_array().context("summary input")?;
    assert!(
        input.iter().all(|item| item["type"] == "message"),
        "visible activity must be inert transcript text, not callable tooling"
    );

    release_remote.send(()).expect("checkpoint gate is active");
    timeout(WAIT, test.codex.wait_for_background_compaction_for_test()).await?;
    let continue_with = |prompt| {
        stream.mount_response(
            has_input(prompt),
            vec![chunk(vec![responses::ev_completed(
                "continue-with-checkpoint",
            )])],
        )
    };
    let mut live = continue_with(FOLLOWUP).await;
    timeout(WAIT, submit_followup(&test.codex, FOLLOWUP)).await??;
    let live_request = timeout(WAIT, live.wait_for_request()).await?;
    assert_checkpoint_input(&live_request.body_json());
    assert!(live_request.body_contains_text(NEXT_PROMPT));
    assert!(!live_request.body_contains_text(ACTIVITY_SUMMARY));

    release_summary.send(()).expect("summary gate is active");
    let EventMsg::ContextCompactionSummaryUpdated(update) = wait_for_event_with_timeout(
        &test.codex,
        |event| matches!(event, EventMsg::ContextCompactionSummaryUpdated(_)),
        WAIT,
    )
    .await
    else {
        unreachable!("waited for the visible activity summary");
    };
    assert_eq!(update.item.summary.as_deref(), Some(ACTIVITY_SUMMARY));

    let mut cold = continue_with(RECOVERY).await;
    let resumed = cold_resume_activity_thread(&test).await?;
    timeout(WAIT, submit_followup(&resumed.thread, RECOVERY)).await??;
    let cold_request = timeout(WAIT, cold.wait_for_request()).await?;
    assert_checkpoint_input(&cold_request.body_json());
    assert!(cold_request.body_contains_text(NEXT_PROMPT));
    assert!(!cold_request.body_contains_text(ACTIVITY_SUMMARY));
    resumed.thread.shutdown_and_wait().await?;
    stream.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_midturn_compaction_reports_the_reinjected_inventory() -> Result<()> {
    struct InventoryContributor;
    impl ContextContributor for InventoryContributor {
        fn contribute_turn_context<'a>(
            &'a self,
            _input: TurnContextContributionInput<'a>,
        ) -> ExtensionFuture<'a, Vec<PromptFragment>> {
            Box::pin(async {
                vec![PromptFragment::developer_policy(
                    INVENTORY,
                    ContentItemKind("skills.catalog".to_string()),
                )]
            })
        }
    }
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_function_call(
                    "plan",
                    "update_plan",
                    r#"{"plan":[{"step":"done","status":"completed"}]}"#,
                ),
                responses::ev_completed_with_tokens("plan", /*total_tokens*/ 330_000),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("summary", "LOCAL_HANDOFF"),
                responses::ev_completed_with_tokens("compact", /*total_tokens*/ 200),
            ]),
            responses::sse(vec![responses::ev_completed("final")]),
        ],
    )
    .await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.prompt_contributor(Arc::new(InventoryContributor));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .features
                .disable(Feature::RemoteCompaction)
                .expect("use local compaction");
            config.model_auto_compact_token_limit = Some(200_000);
            config.update_plan_enabled = true;
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "make a plan".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let event = wait_for_event_with_timeout(
        &test.codex,
        |event| {
            matches!(
                event, EventMsg::ItemCompleted(completed)
                    if matches!(completed.item, TurnItem::ContextCompaction(_))
            )
        },
        WAIT,
    )
    .await;
    let EventMsg::ItemCompleted(completed) = event else {
        unreachable!()
    };
    let TurnItem::ContextCompaction(compacted) = completed.item else {
        unreachable!()
    };
    assert_eq!(compacted.available_skills, vec!["retained".to_string()]);
    assert_eq!(compacted.decode_error, None);
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = requests.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].body_contains_text(INVENTORY));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

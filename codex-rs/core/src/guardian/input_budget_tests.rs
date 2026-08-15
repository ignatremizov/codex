//! Exercises reviewer history safety at cancellation and budget boundaries.

use super::*;
use codex_guardian_context::ContextBudgeting;
use codex_guardian_context::ContextPresentation;
use codex_guardian_context::ContextProfile;
use codex_guardian_context::NodeReplContext;
use codex_guardian_context::NodeReplResponse;
use codex_guardian_context::NodeReplReviewEvidenceMode;
use codex_guardian_context::PlannedAction;
use codex_guardian_context::PlannedActionKind;
use codex_guardian_context::SectionInput;
use codex_guardian_context::TruncationObservation;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::user_input::UserInput;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use test_case::test_case;

#[tokio::test]
#[test_case(128_000; "accepted_input")]
#[test_case(1; "rejected_input")]
async fn finalization_exports_loss_totals_only_for_accepted_input(window: i64) {
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-core",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .unwrap();
    let (mut session, mut turn) = crate::session::tests::make_session_and_context().await;
    session.services.session_telemetry = session
        .services
        .session_telemetry
        .clone()
        .with_metrics(metrics.clone());
    Arc::make_mut(&mut turn.config).model_context_window = Some(window);
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let mut context = required_context("required action".to_owned());
    // Composition and final selection can reduce the same component multiple times.
    context.truncations = [(256, 100), (64, 40), (16, 0)]
        .into_iter()
        .map(|(original_bytes, retained_bytes)| TruncationObservation {
            source: None,
            component: "conversation_transcript",
            original_bytes,
            retained_bytes,
        })
        .collect();
    let mut input = vec![TurnInput::UserInput {
        metadata: Default::default(),
        content: context
            .clone()
            .into_user_inputs()
            .unwrap()
            .into_iter()
            .map(ResolvedUserInput::from_client)
            .collect(),
        client_id: None,
    }];
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            context,
            elastic: None,
        });
    assert_eq!(
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .is_ok(),
        window > 1,
    );
    // A second finalization has no pending input and must not emit the loss twice.
    if window > 1 {
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .unwrap();
    }
    let snapshot = metrics.snapshot().unwrap();
    let mut counts = BTreeMap::new();
    let mut bytes = BTreeMap::new();
    for metric in snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        match metric.name() {
            codex_otel::GUARDIAN_REVIEW_TRUNCATION_METRIC => {
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("expected loss counter");
                };
                for point in sum.data_points() {
                    let tags = point
                        .attributes()
                        .filter(|attr| matches!(attr.key.as_str(), "component" | "disposition"))
                        .map(|attr| (attr.key.as_str().to_owned(), attr.value.to_string()))
                        .collect::<BTreeMap<_, _>>();
                    counts.insert(tags, point.value());
                }
            }
            codex_otel::GUARDIAN_REVIEW_TRUNCATION_BYTES_METRIC => {
                let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
                    panic!("expected loss histogram");
                };
                for point in histogram.data_points() {
                    let tags = point
                        .attributes()
                        .filter(|attr| {
                            matches!(
                                attr.key.as_str(),
                                "component" | "disposition" | "measurement"
                            )
                        })
                        .map(|attr| (attr.key.as_str().to_owned(), attr.value.to_string()))
                        .collect::<BTreeMap<_, _>>();
                    bytes.insert(tags, (point.count(), point.sum()));
                }
            }
            _ => {}
        }
    }
    let mut expected_counts = BTreeMap::new();
    let mut expected_bytes = BTreeMap::new();
    if window > 1 {
        for (disposition, original, retained) in
            [("omitted", 16.0, 0.0), ("truncated", 320.0, 140.0)]
        {
            let tags = BTreeMap::from([
                ("component".to_owned(), "conversation_transcript".to_owned()),
                ("disposition".to_owned(), disposition.to_owned()),
            ]);
            expected_counts.insert(tags.clone(), 1);
            for (measurement, value) in [
                ("original", original),
                ("retained", retained),
                ("omitted", original - retained),
            ] {
                let mut tags = tags.clone();
                tags.insert("measurement".to_owned(), measurement.to_owned());
                expected_bytes.insert(tags, (1, value));
            }
        }
    }
    assert_eq!((counts, bytes), (expected_counts, expected_bytes));
}

fn required_context(text: String) -> ComposedContext {
    let action = PlannedAction {
        arguments_truncated: false,
        tool_descriptions: None,
        kind: PlannedActionKind::Command { json: text },
        reason: None,
    };
    let profile = ContextProfile::synchronous();
    let context =
        super::super::prompt::collect_guardian_context(codex_guardian_context::SectionInput {
            target: profile.target,
            history: &[],
            transcript: &profile.transcript,
            is_selected_exec_output: None,
            root_conversation: &[],
            root_conversation_candidates: None,
            trusted_user_answers: &[],
            planned_action: Some(&action),
            permissions: None,
            previous_reviews: None,
            trusted_tool: None,
            trusted_skill_paths: &[],
            images: None,
            node_repl: None,
        })
        .expect("collect required context");
    codex_guardian_context::prepare_context(
        std::borrow::Cow::Owned(context),
        &profile,
        /*entry_number_offset*/ 0,
        ContextPresentation::SyncFull {
            session_id: "test-parent",
        },
        codex_guardian_context::ContextBudgeting::Fixed,
        &[],
    )
    .expect("prepare required context")
}

#[tokio::test]
async fn cancelled_startup_does_not_record_unselected_review_evidence() {
    let (session, turn, events) = crate::session::tests::make_session_and_context_with_rx().await;
    let context = required_context("unselected review evidence ".repeat(/*n*/ 10_000));
    let content = context
        .clone()
        .into_user_inputs()
        .unwrap()
        .into_iter()
        .map(ResolvedUserInput::from_client)
        .collect();
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            context,
            elastic: None,
        });
    session
        .set_session_startup_prewarm(
            crate::session::startup_prewarm::SessionStartupPrewarmHandle::new(
                tokio::spawn(std::future::pending()),
                std::time::Instant::now(),
                crate::client::WEBSOCKET_CONNECT_TIMEOUT,
                /*producer_span_link*/ None,
            ),
        )
        .await;
    session
        .spawn_task(
            turn,
            vec![TurnInput::UserInput {
                metadata: Default::default(),
                content,
                client_id: None,
            }],
            crate::tasks::RegularTask::new(),
        )
        .await;
    let started = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(started.msg, EventMsg::TurnStarted(_)));
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;

    let history = session.clone_history().await;
    let recorded = history.raw_items().collect::<Vec<_>>();
    assert!(
        !serde_json::to_string(&recorded)
            .unwrap()
            .contains("unselected review evidence")
    );
    assert!(
        session
            .services
            .thread_extension_data
            .get::<PendingReviewContext>()
            .is_some()
    );
}

#[tokio::test]
async fn feasibility_rejects_required_evidence_inside_the_reserved_margin() {
    let (session, mut turn) = crate::session::tests::make_session_and_context().await;
    let context = required_context("required action".to_owned());
    let base = session.get_prompt_base_instructions().await;
    let prefix = codex_protocol::protocol::TruncationPolicy::Bytes(base.text.len()).token_budget();
    let model = Arc::make_mut(&mut Arc::make_mut(&mut turn.initial_settings).model_info);
    model.effective_context_window_percent = 100;
    Arc::make_mut(&mut turn.config).model_context_window =
        Some(i64::try_from(context.estimated_tokens() + prefix + 128).unwrap());
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            context,
            elastic: None,
        });

    assert!(check_pending(&session, &turn).await.is_err());
}

#[tokio::test]
async fn finalization_overflow_marks_the_reviewer_exhausted() {
    let (session, mut turn) = crate::session::tests::make_session_and_context().await;
    Arc::make_mut(&mut turn.config).model_context_window = Some(1);
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let context = required_context("required action".to_owned());
    let mut input = vec![TurnInput::UserInput {
        metadata: Default::default(),
        content: context
            .clone()
            .into_user_inputs()
            .unwrap()
            .into_iter()
            .map(ResolvedUserInput::from_client)
            .collect(),
        client_id: None,
    }];
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            context,
            elastic: None,
        });

    assert!(
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .is_err()
    );
    assert!(
        session
            .services
            .thread_extension_data
            .get::<super::super::request_budget::ExhaustedReviewBudget>()
            .is_some()
    );
}

#[tokio::test]
#[test_case(ContextBudgeting::Fixed; "fixed")]
#[test_case(ContextBudgeting::Elastic; "elastic")]
async fn compacted_review_restores_originals_once_and_persists_the_request_prefix(
    budgeting: ContextBudgeting,
) {
    const LARGE_INSTRUCTION_REPEATS: usize = 224;
    let instruction = "Do not publish. ".repeat(match budgeting {
        ContextBudgeting::Fixed => 1,
        ContextBudgeting::Elastic => LARGE_INSTRUCTION_REPEATS,
    });
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    session
        .record_prompt_and_emit_turn_item(
            &step.turn,
            &step.settings.model_info,
            &[ResolvedUserInput::text(instruction.clone())],
            codex_thread_store::PersistContext::Standard,
            crate::session::PromptInputKind::User {
                client_id: None,
                metadata: crate::session::UserInputMetadata {
                    acceptance_order: Some(0),
                    ..Default::default()
                },
            },
            Vec::new(),
        )
        .await
        .expect("record original reviewer input");
    let collected = super::super::prompt::collect_guardian_prompt_items_with_parent_turn(
        &session,
        super::super::prompt::GuardianTranscriptHistory::Retained(
            session.conversation_history_snapshot().await.as_ref(),
        ),
        /*parent_context*/ None,
        super::super::ApprovalRequestReasons {
            approval: None,
            retry: None,
        },
        super::super::GuardianApprovalRequest::RequestPermissions {
            id: "review".to_owned(),
            environment_id: "local".to_owned(),
            turn_id: "parent".to_owned(),
            reason: None,
            permissions: Default::default(),
        },
        /*is_selected_exec_output*/ None,
        /*reviewed_node_repl_evidence_sequence*/ 0,
    )
    .await
    .unwrap();
    let context = codex_guardian_reviewer::compose_guardian_prompt_for_pending_input(
        collected.sections,
        &collected.profile,
        super::super::prompt::GuardianPromptMode::Full,
        collected.history_version,
        &collected.session_id,
        collected.node_repl_evidence_sequence,
        codex_guardian_reviewer::DeferredPromptPreparation {
            budgeting,
            reviewer_history: &[],
        },
    )
    .unwrap()
    .context;
    let elastic = (budgeting == ContextBudgeting::Elastic)
        .then(core_test_support::guardian::elastic_budget_config);
    step.turn.extension_data.insert(RetainedReviewContext {
        context: context.retained_instructions(),
        elastic,
        history_version: session.clone_history().await.history_version(),
    });
    // Simulate a reviewer compaction that discarded the earlier user-message block.
    session
        .replace_history(vec![], /*reference_context_item*/ None)
        .await;
    let mut prompt = build_prompt(
        vec![],
        &step,
        session.get_prompt_base_instructions().await,
        /*incremental_tools*/ false,
    );
    let metadata = session
        .responses_metadata(&step, CodexResponsesRequestKind::Turn)
        .await;
    super::super::request_budget::prepare_prompt(&session, &mut prompt, &step, &metadata)
        .await
        .unwrap();
    let restored = serde_json::to_string(&prompt.input).unwrap();
    assert!(restored.contains("Do not publish."));
    assert_eq!(
        restored.contains("<truncated"),
        budgeting == ContextBudgeting::Elastic
    );
    let persisted = session
        .clone_history()
        .await
        .for_prompt(
            &step.settings.model_info.input_modalities,
            session.services.image_store.as_ref(),
        )
        .await;
    assert_eq!(prompt.input, persisted);
    assert!(
        persisted
            .iter()
            .all(crate::context::is_guardian_context_message)
    );
    assert!(
        !persisted
            .iter()
            .any(crate::context::is_user_authorization_message)
    );
    super::super::request_budget::prepare_prompt(&session, &mut prompt, &step, &metadata)
        .await
        .unwrap();
    assert_eq!(prompt.input, persisted);
}

#[test_case(false, ContextBudgeting::Fixed, true; "text_fixed_images")]
#[test_case(true, ContextBudgeting::Fixed, true; "native_fixed_images")]
#[test_case(false, ContextBudgeting::Elastic, true; "text_elastic_images")]
#[test_case(true, ContextBudgeting::Elastic, true; "native_elastic_images")]
#[test_case(false, ContextBudgeting::Fixed, false; "text_fixed_no_images")]
#[test_case(true, ContextBudgeting::Fixed, false; "native_fixed_no_images")]
#[test_case(false, ContextBudgeting::Elastic, false; "text_elastic_no_images")]
#[test_case(true, ContextBudgeting::Elastic, false; "native_elastic_no_images")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_selection_uses_post_compaction_history_without_replaying_text(
    native_transcript: bool,
    budgeting: ContextBudgeting,
    supports_images: bool,
) {
    const IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let (session, mut turn) = crate::session::tests::make_session_and_context().await;
    Arc::make_mut(&mut turn.config)
        .features
        .disable(Feature::UnifiedImageBudget)
        .unwrap();
    crate::session::tests::update_turn_settings_for_test(&mut turn, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.origin = ModelOrigin::Provider;
        model.context_window = Some(100_000);
        model.max_context_window = Some(100_000);
        model.input_modalities = vec![InputModality::Text];
        if supports_images {
            model.input_modalities.push(InputModality::Image);
        }
    });
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let screenshot = UserInput::Image {
        image: ImageReference::Inline {
            image_url: IMAGE.to_owned(),
        },
        detail: Some(ImageDetail::High),
    };
    let responses = [Arc::new(NodeReplResponse {
        sequence: 7,
        provenance: "tool=node_repl.js cell=1 call=screenshot".to_owned(),
        items: vec![screenshot.clone()],
    })];
    let evidence = NodeReplContext {
        responses: &responses,
        omitted_responses: 0,
        mode: NodeReplReviewEvidenceMode::Multimodal,
        budgeting,
    };
    let parent_history = Vec::from_iter(native_transcript.then_some(ResponseItem::AgentMessage {
        id: None,
        author: "/root".into(),
        recipient: "/root/worker".into(),
        content: vec![AgentMessageInputContent::EncryptedContent {
            encrypted_content: "opaque-parent-reply".to_owned(),
        }],
        internal_chat_message_metadata_passthrough: None,
    }));
    let mut profile = ContextProfile::synchronous();
    profile.transcript.options.frame_native_agent_actions = native_transcript;
    let context = super::super::prompt::collect_guardian_context(SectionInput {
        target: profile.target,
        history: &parent_history,
        transcript: &profile.transcript,
        is_selected_exec_output: None,
        root_conversation: &[],
        root_conversation_candidates: None,
        trusted_user_answers: &[],
        planned_action: None,
        permissions: None,
        previous_reviews: None,
        trusted_tool: None,
        trusted_skill_paths: &[],
        images: None,
        node_repl: Some(&evidence),
    })
    .unwrap();
    let context = codex_guardian_reviewer::compose_guardian_prompt_for_pending_input(
        context,
        &profile,
        super::super::prompt::GuardianPromptMode::Full,
        /*history_version*/ 0,
        "test-parent",
        /*node_repl_evidence_sequence*/ 7,
        codex_guardian_reviewer::DeferredPromptPreparation {
            budgeting,
            reviewer_history: &[],
        },
    )
    .unwrap()
    .context;
    let admitted_text = UserInput::Text {
        text: "already-admitted REPL text".to_owned(),
        text_elements: Vec::new(),
    };
    for history_contains_image in [true, false] {
        session
            .services
            .thread_extension_data
            .insert(PendingReviewContext {
                context: context.clone(),
                elastic: (budgeting == ContextBudgeting::Elastic)
                    .then(elastic_policy_for_input_tests),
            });
        let mut retained = vec![ResolvedUserInput::from_client(admitted_text.clone())];
        if history_contains_image {
            retained.push(ResolvedUserInput::from_client(screenshot.clone()));
        }
        session
            .replace_history(
                vec![session.response_item_from_user_input(&retained)],
                /*reference_context_item*/ None,
            )
            .await;
        let content = match context.clone().into_user_inputs() {
            Ok(content) => {
                assert!(!native_transcript);
                content
            }
            Err(codex_guardian_context::SectionError::UnsupportedDelivery {
                section: "conversation_transcript",
            }) => {
                assert!(native_transcript);
                vec![UserInput::Text {
                    text: super::super::prompt::GUARDIAN_TRANSCRIPT_START.to_owned(),
                    text_elements: Vec::new(),
                }]
            }
            Err(error) => panic!("unexpected review conversion: {error}"),
        };
        let mut input = vec![TurnInput::UserInput {
            metadata: Default::default(),
            content: content
                .into_iter()
                .map(ResolvedUserInput::from_client)
                .collect(),
            client_id: None,
        }];
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .unwrap();

        let mut expected = context.clone();
        let retains_screenshot = supports_images && !history_contains_image;
        expected.retain_images(|_, _| retains_screenshot);
        // A screenshot already in reviewer history is available without a second copy.
        let omission_notice = (budgeting == ContextBudgeting::Elastic && !supports_images)
            .then(|| GuardianBudgetOmission.render().into_text().unwrap());
        if native_transcript {
            let actual = input
                .iter()
                .map(|input| {
                    let TurnInput::ResponseItem(envelope) = input else {
                        panic!("native review context must retain its message boundaries");
                    };
                    let mut item = envelope.item.clone();
                    if let ResponseItem::Message {
                        internal_chat_message_metadata_passthrough,
                        ..
                    } = &mut item
                    {
                        // Session-owned user-content kinds are not part of the source context.
                        // Native author, recipient, ciphertext, and message order remain exact.
                        *internal_chat_message_metadata_passthrough = None;
                    }
                    item
                })
                .collect::<Vec<_>>();
            let mut expected = expected.into_messages();
            if let Some(text) = omission_notice {
                let Some(ResponseItem::Message { content, .. }) = expected.last_mut() else {
                    panic!("expected final reviewer message");
                };
                content.push(ContentItem::InputText { text });
            }
            assert_eq!(actual, expected);
            assert!(actual.contains(&parent_history[0]));
        } else {
            let actual = match &input[..] {
                [TurnInput::UserInput { content, .. }] => {
                    session.response_item_from_user_input(content)
                }
                [TurnInput::ResponseItem(envelope)] => envelope.item.clone(),
                _ => panic!("expected one finalized review input"),
            };
            let mut expected = expected.into_user_inputs().unwrap();
            if let Some(text) = omission_notice {
                expected.push(UserInput::Text {
                    text,
                    text_elements: Vec::new(),
                });
            }
            let expected = session.response_item_from_user_input(
                &expected
                    .into_iter()
                    .map(ResolvedUserInput::from_client)
                    .collect::<Vec<_>>(),
            );
            assert_eq!(actual, expected);
            assert!(
                !serde_json::to_string(&actual)
                    .unwrap()
                    .contains("already-admitted REPL text")
            );
        }
    }
}

fn elastic_policy_for_input_tests() -> codex_guardian_context::ElasticBudgetConfig {
    let section = codex_guardian_context::ElasticSection::TrustedSkills;
    let mut policy = codex_guardian_context::ElasticBudgetConfig::default();
    policy.sections.insert(
        section,
        codex_guardian_context::ElasticSectionLimits::new(
            /*min_total_section_tokens*/ 1, /*max_section_entry_tokens*/ 1,
        )
        .unwrap(),
    );
    let minimum = codex_guardian_context::DEFAULT_MAX_INPUT_TOKENS
        - usize::try_from(policy.total_minimum_tokens()).unwrap()
        + 1;
    policy.sections.insert(
        section,
        codex_guardian_context::ElasticSectionLimits::new(
            minimum, /*max_section_entry_tokens*/ 1,
        )
        .unwrap(),
    );
    policy
}

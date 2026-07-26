use std::sync::Arc;
use std::time::Duration;

use crate::session::Submission;
use codex_protocol::approvals::ExecPolicyAmendment;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::TurnAbortReason;
use pretty_assertions::assert_eq;
use tokio::time::Instant;

use super::CommandApprovalOrigin;
use super::CommandApprovalWaiter;
use super::PendingCommandApproval;
use super::Session;
use crate::session::approval_test_support::start_approval_turn;
use crate::session::handlers;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::turn_context::TurnContext;

#[derive(Clone, Copy)]
enum SubmitMode {
    Ordinary,
    Nonblocking,
    Traced,
    ExplicitId,
    Forwarded,
}

async fn register(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    deadline: Option<Instant>,
) -> CommandApprovalWaiter {
    let origin = Arc::clone(
        &session
            .active_turn
            .lock()
            .await
            .as_ref()
            .expect("active turn")
            .turn_state,
    );
    let (pending, waiter) = PendingCommandApproval::new(
        &origin,
        turn.sub_id.clone(),
        turn.sub_id.clone(),
        codex_protocol::approvals::ExecApprovalKind::Command,
        CommandApprovalOrigin::RootCommand,
        deadline,
    );
    origin
        .lock()
        .await
        .command_approvals
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert("approval".into(), pending);
    waiter
}

fn response(turn: &TurnContext, submission_id: &str, decision: ReviewDecision) -> Submission {
    Submission {
        message_delivery: None,
        id: submission_id.into(),
        op: Op::ExecApproval {
            id: "approval".into(),
            turn_id: Some(turn.sub_id.clone()),
            decision,
        }
        .into(),
        turn_extension_init: None,
        trace: None,
        parent_turn_id: None,
        root_turn_id: None,
        residency_guard: None,
    }
}

fn protocol_op(submission: Submission) -> Op {
    match submission.op {
        crate::session::submission::SubmissionOp::Protocol(op) => *op,
        _ => panic!("expected an approval op"),
    }
}

#[tokio::test]
async fn every_submission_path_transfers_one_claim_to_the_ordered_queue() {
    for mode in [
        SubmitMode::Ordinary,
        SubmitMode::Nonblocking,
        SubmitMode::Traced,
        SubmitMode::ExplicitId,
        SubmitMode::Forwarded,
    ] {
        let (session, turn, events) = make_session_and_context_with_rx().await;
        start_approval_turn(&session, &turn, &events).await;
        let waiter = register(&session, &turn, /*deadline*/ None).await;
        let (tx_sub, rx_sub) = async_channel::bounded(/*cap*/ 4);
        let (_tx_event, rx_event) = async_channel::unbounded();
        let io = Arc::new(crate::session::SessionIo {
            tx_sub,
            session: Arc::downgrade(&session),
            rx_event,
            submission_admission: Arc::clone(&session.submission_admission),
            agent_status: tokio::sync::watch::channel(
                codex_protocol::protocol::AgentStatus::PendingInit,
            )
            .1,
            session_loop_termination: crate::session::completed_session_loop_termination(),
        });
        let submission = response(&turn, "explicit", ReviewDecision::Approved);
        let residency = Arc::new(tokio::sync::RwLock::new(()));
        let id = match mode {
            SubmitMode::Ordinary => io.submit(protocol_op(submission)).await.unwrap(),
            SubmitMode::Nonblocking => io.try_submit(protocol_op(submission)).unwrap(),
            SubmitMode::Traced => io
                .submit_with_trace(
                    protocol_op(submission),
                    /*trace*/ None,
                    Some("parent".into()),
                    Some("root".into()),
                    Some(Arc::clone(&residency).read_owned().await),
                    /*message_delivery*/ None,
                )
                .await
                .unwrap(),
            SubmitMode::ExplicitId => {
                io.submit_with_id(Box::new(submission)).await.unwrap();
                "explicit".into()
            }
            SubmitMode::Forwarded => crate::codex_delegate::forward_session_io(
                Arc::clone(&io),
                tokio_util::sync::CancellationToken::new(),
            )
            .submit(protocol_op(submission))
            .await
            .unwrap(),
        };
        assert!(
            io.try_submit(protocol_op(response(
                &turn,
                "duplicate",
                ReviewDecision::Approved
            )))
            .is_err()
        );
        let queued = rx_sub.recv().await.expect("accepted approval");
        assert_eq!(queued.submission.id, id);
        if matches!(mode, SubmitMode::Traced) {
            assert!(
                residency.try_write().is_err(),
                "accepted work retains residency"
            );
            assert_eq!(
                (
                    queued.submission.parent_turn_id,
                    queued.submission.root_turn_id
                ),
                (Some("parent".into()), Some("root".into()))
            );
        }
        handlers::exec_approval(
            &session,
            "approval".into(),
            Some(turn.sub_id.clone()),
            ReviewDecision::Approved,
            &id,
            queued.approval,
        )
        .await;
        drop(queued.submission.residency_guard);
        assert!(
            residency.try_write().is_ok(),
            "processed envelope releases residency"
        );
        assert_eq!(waiter.wait().await, ReviewDecision::Approved);
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

#[tokio::test]
async fn origin_scoped_abort_preserves_the_supplied_terminal_error() {
    use codex_protocol::protocol::CodexErrorInfo;
    use codex_protocol::protocol::ErrorEvent;
    use codex_protocol::protocol::EventMsg;

    let (session, turn, events) = make_session_and_context_with_rx().await;
    start_approval_turn(&session, &turn, &events).await;
    let error = ErrorEvent {
        message: "upstream abort detail".into(),
        codex_error_info: Some(CodexErrorInfo::Other),
        misalignment: None,
    };
    assert!(
        session
            .abort_turn_if_active(
                &turn.sub_id,
                TurnAbortReason::Interrupted,
                Some(error.clone())
            )
            .await
    );
    let aborted = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            let event = events.recv().await.expect("abort event stream");
            if let EventMsg::TurnAborted(aborted) = event.msg
                && aborted.turn_id.as_deref() == Some(turn.sub_id.as_str())
            {
                break aborted;
            }
        }
    })
    .await
    .expect("terminal abort must arrive");
    assert_eq!(aborted.error, Some(error));
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn timely_claim_is_consumed_after_deadline_under_origin_exclusion() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    start_approval_turn(&session, &turn, &events).await;
    tokio::time::pause();
    let waiter = register(
        &session,
        &turn,
        Some(Instant::now() + Duration::from_secs(/*secs*/ 5)),
    )
    .await;
    let submission = response(&turn, "timely", ReviewDecision::Approved);
    let claim = session
        .claim_command_approval(&submission)
        .await
        .unwrap()
        .unwrap();
    assert!(session.claim_command_approval(&submission).await.is_err());
    tokio::time::advance(Duration::from_secs(/*secs*/ 5)).await;
    let accepted = session
        .consume_command_approval("approval", "timely", claim)
        .await
        .expect("timely authority survives ordered queue delay");
    assert!(session.active_turn.try_lock().is_err());
    // Policy persistence in the handler uses this same retained exclusion.
    drop(accepted.active_guard);
    accepted.pending.reply(ReviewDecision::Approved);
    assert_eq!(waiter.wait().await, ReviewDecision::Approved);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn clearing_a_claim_then_reusing_the_key_preserves_the_replacement() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    start_approval_turn(&session, &turn, &events).await;
    let old_waiter = register(&session, &turn, /*deadline*/ None).await;
    let old = response(&turn, "old", ReviewDecision::Approved);
    let old_claim = session.claim_command_approval(&old).await.unwrap().unwrap();
    let new_waiter = register(&session, &turn, /*deadline*/ None).await;
    let new = response(&turn, "new", ReviewDecision::Approved);
    let new_claim = session.claim_command_approval(&new).await.unwrap().unwrap();

    assert!(
        session
            .consume_command_approval("approval", "old", old_claim)
            .await
            .is_none()
    );
    assert!(session.claim_command_approval(&old).await.is_err());
    let accepted = session
        .consume_command_approval("approval", "new", new_claim)
        .await
        .unwrap();
    drop(accepted.active_guard);
    accepted.pending.reply(ReviewDecision::Approved);
    assert_eq!(old_waiter.wait().await, ReviewDecision::Abort);
    assert_eq!(new_waiter.wait().await, ReviewDecision::Approved);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn stale_abort_and_policy_decisions_cannot_affect_a_replacement_turn() {
    for decision in [
        ReviewDecision::Abort,
        ReviewDecision::ApprovedExecpolicyAmendment {
            proposed_execpolicy_amendment: ExecPolicyAmendment::new(vec![
                "approval-policy-sentinel".into(),
            ]),
        },
    ] {
        let (session, turn, events) = make_session_and_context_with_rx().await;
        start_approval_turn(&session, &turn, &events).await;
        let old_waiter = register(&session, &turn, /*deadline*/ None).await;
        let old = response(&turn, "old", decision.clone());
        let old_claim = session.claim_command_approval(&old).await.unwrap();
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
        // Even identical external turn/item keys cannot authorize a different TurnState.
        start_approval_turn(&session, &turn, &events).await;
        let new_waiter = register(&session, &turn, /*deadline*/ None).await;
        let policy_before = session.services.exec_policy.current();
        let policy_path = crate::exec_policy::default_policy_path(turn.config.codex_home.as_path());
        let disk_before = tokio::fs::read(&policy_path).await.ok();

        handlers::exec_approval(
            &session,
            "approval".into(),
            Some(turn.sub_id.clone()),
            decision,
            "old",
            old_claim,
        )
        .await;

        assert!(Arc::ptr_eq(
            &policy_before,
            &session.services.exec_policy.current()
        ));
        assert_eq!(disk_before, tokio::fs::read(&policy_path).await.ok());
        assert!(
            session
                .is_root_command_approval("approval", &turn.sub_id)
                .await
        );
        assert_eq!(old_waiter.wait().await, ReviewDecision::Abort);
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
        assert_eq!(new_waiter.wait().await, ReviewDecision::Abort);
    }
}

#[tokio::test]
async fn unclaimed_raw_decision_cannot_persist_policy_or_interrupt() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    start_approval_turn(&session, &turn, &events).await;
    let waiter = register(&session, &turn, /*deadline*/ None).await;
    for decision in [
        ReviewDecision::Abort,
        ReviewDecision::ApprovedExecpolicyAmendment {
            proposed_execpolicy_amendment: ExecPolicyAmendment::new(vec![
                "unclaimed-policy-sentinel".into(),
            ]),
        },
    ] {
        let policy = session.services.exec_policy.current();
        handlers::exec_approval(
            &session,
            "approval".into(),
            Some(turn.sub_id.clone()),
            decision,
            "raw",
            /*claim*/ None,
        )
        .await;
        assert!(Arc::ptr_eq(
            &policy,
            &session.services.exec_policy.current()
        ));
        assert!(
            session
                .is_root_command_approval("approval", &turn.sub_id)
                .await
        );
    }
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    assert_eq!(waiter.wait().await, ReviewDecision::Abort);
}

async fn request_composed_approval(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    kind: codex_protocol::approvals::ExecApprovalKind,
    network: Option<(
        codex_protocol::protocol::NetworkApprovalContext,
        crate::session::NetworkApprovalTurn,
    )>,
) -> ReviewDecision {
    let decisions =
        (kind == codex_protocol::approvals::ExecApprovalKind::HumanCommand).then(|| {
            vec![
                ReviewDecision::Approved,
                ReviewDecision::denied("rejected by user"),
                ReviewDecision::Abort,
            ]
        });
    session
        .request_command_approval(
            &turn,
            kind,
            crate::guardian::GuardianReviewContext::from(Arc::clone(&turn)).model_context(),
            "managed-command-provenance".into(),
            /*timing_call_id*/ None,
            /*approval_id*/ None,
            /*environment_id*/ None,
            vec!["approval-policy-sentinel".into()],
            turn.config.cwd.clone().into(),
            /*reason*/ None,
            network,
            /*proposed_execpolicy_amendment*/ None,
            /*additional_permissions*/ None,
            decisions,
            /*command_environment*/ None,
            /*command_approval*/ None,
        )
        .await
}

#[tokio::test]
async fn timely_managed_command_claim_cannot_broaden_or_persist_the_grant() {
    use codex_protocol::approvals::ExecApprovalKind;
    use codex_protocol::protocol::EventMsg;

    for decision in [
        ReviewDecision::Approved,
        ReviewDecision::TimedOut,
        ReviewDecision::ApprovedForSession,
        ReviewDecision::ApprovedExecpolicyAmendment {
            proposed_execpolicy_amendment: ExecPolicyAmendment::new(vec![
                "approval-policy-sentinel".into(),
            ]),
        },
    ] {
        let (session, mut turn, events) = make_session_and_context_with_rx().await;
        Arc::make_mut(&mut Arc::get_mut(&mut turn).unwrap().config).approval_timeout_ms =
            Some(30_000);
        start_approval_turn(&session, &turn, &events).await;
        let policy_before = session.services.exec_policy.current();
        let policy_path = crate::exec_policy::default_policy_path(turn.config.codex_home.as_path());
        let disk_before = tokio::fs::read(&policy_path).await.ok();
        let request = tokio::spawn(request_composed_approval(
            Arc::clone(&session),
            Arc::clone(&turn),
            ExecApprovalKind::HumanCommand,
            None,
        ));
        let EventMsg::ExecApprovalRequest(approval) = events.recv().await.unwrap().msg else {
            panic!("expected managed command approval");
        };
        assert_eq!(approval.kind, ExecApprovalKind::HumanCommand);
        assert!(approval.expires_at_ms.is_some());
        assert!(approval.proposed_execpolicy_amendment.is_none());
        assert_eq!(
            approval.available_decisions,
            Some(vec![
                ReviewDecision::Approved,
                ReviewDecision::denied("rejected by user"),
                ReviewDecision::Abort,
            ])
        );
        assert!(
            !session
                .is_root_command_approval(&approval.effective_approval_id(), &approval.turn_id)
                .await
        );
        let expected = match &decision {
            ReviewDecision::Approved | ReviewDecision::TimedOut => decision.clone(),
            _ => {
                ReviewDecision::denied("Managed command policy requires a one-time human approval.")
            }
        };
        crate::session::approval_test_support::respond_to_approval(&session, &approval, decision)
            .await;
        assert_eq!(request.await.unwrap(), expected);
        assert!(Arc::ptr_eq(
            &policy_before,
            &session.services.exec_policy.current()
        ));
        assert_eq!(disk_before, tokio::fs::read(&policy_path).await.ok());
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

#[tokio::test(start_paused = true)]
async fn network_timeout_and_cancellation_resolve_original_prompt_without_revoking_servicer() {
    use crate::session::NetworkApprovalTurn;
    use codex_protocol::approvals::ExecApprovalKind;
    use codex_protocol::protocol::Event;
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::protocol::NetworkApprovalContext;
    use codex_protocol::protocol::NetworkApprovalProtocol;

    for cancel_request in [false, true] {
        let (session, mut origin, events) = make_session_and_context_with_rx().await;
        Arc::make_mut(&mut Arc::get_mut(&mut origin).unwrap().config).approval_timeout_ms =
            Some(25);
        let (servicing, _) = session
            .new_turn_with_sub_id(
                "servicing-network-turn".into(),
                crate::session::SessionSettingsUpdate::default(),
                crate::session::turn_context::NewTurnContextOptions::default(),
            )
            .await
            .unwrap();
        assert_ne!(origin.sub_id, servicing.sub_id);
        start_approval_turn(&session, &servicing, &events).await;
        let service_state = Arc::clone(
            &session
                .active_turn
                .lock()
                .await
                .as_ref()
                .unwrap()
                .turn_state,
        );
        let context = NetworkApprovalContext {
            host: "example.com".into(),
            protocol: NetworkApprovalProtocol::Https,
        };
        let request = tokio::spawn(request_composed_approval(
            Arc::clone(&session),
            Arc::clone(&origin),
            ExecApprovalKind::Command,
            Some((context.clone(), NetworkApprovalTurn::AnyActive)),
        ));
        let Event { id, msg } = events.recv().await.unwrap();
        let EventMsg::ExecApprovalRequest(approval) = msg else {
            panic!("expected network approval");
        };
        assert_eq!(id, origin.sub_id);
        assert_eq!(approval.turn_id, origin.sub_id);
        assert_eq!(approval.expires_at_ms, Some(approval.started_at_ms + 25));
        if cancel_request {
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
        } else {
            tokio::time::advance(Duration::from_millis(25)).await;
            assert_eq!(request.await.unwrap(), ReviewDecision::TimedOut);
        }
        let resolved = events.recv().await.unwrap();
        assert_eq!(resolved.id, origin.sub_id);
        assert!(matches!(
            resolved.msg,
            EventMsg::NetworkApprovalResolved { approval_id }
                if approval_id == approval.effective_approval_id()
        ));
        assert!(events.try_recv().is_err());
        assert!(
            service_state
                .lock()
                .await
                .command_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        {
            let active = session.active_turn.lock().await;
            let active = active.as_ref().unwrap();
            assert!(Arc::ptr_eq(&active.turn_state, &service_state));
            assert_eq!(
                active.task.as_ref().unwrap().turn_context.sub_id,
                servicing.sub_id
            );
            assert!(
                !active
                    .task
                    .as_ref()
                    .unwrap()
                    .cancellation_token
                    .is_cancelled()
            );
        }
        // Originating keeps its stricter binding and cannot use the unrelated servicing turn.
        assert_eq!(
            request_composed_approval(
                Arc::clone(&session),
                Arc::clone(&origin),
                ExecApprovalKind::Command,
                Some((context, NetworkApprovalTurn::Originating)),
            )
            .await,
            ReviewDecision::Abort
        );
        assert!(events.try_recv().is_err());
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

#[tokio::test]
async fn code_mode_command_approval_keeps_presentation_and_revokes_stale_leases() {
    use codex_protocol::approvals::ExecApprovalKind;
    use codex_protocol::protocol::EventMsg;
    use tokio_util::sync::CancellationToken;

    for revoke in ["drop", "cancel", "replace"] {
        let (session, origin, events) = make_session_and_context_with_rx().await;
        let (servicing, _) = session
            .new_turn_with_sub_id(
                "servicing-code-mode-turn".into(),
                crate::session::SessionSettingsUpdate::default(),
                crate::session::turn_context::NewTurnContextOptions::default(),
            )
            .await
            .unwrap();
        assert_ne!(origin.sub_id, servicing.sub_id);
        start_approval_turn(&session, &servicing, &events).await;
        assert_eq!(
            request_composed_approval(
                Arc::clone(&session),
                Arc::clone(&origin),
                ExecApprovalKind::Command,
                None,
            )
            .await,
            ReviewDecision::Abort
        );
        assert!(events.try_recv().is_err());

        let cancelled = CancellationToken::new();
        let mut lease = Some(
            session
                .bind_code_mode_command_approval(
                    &servicing,
                    &origin,
                    "managed-command-provenance",
                    cancelled.clone(),
                )
                .await
                .unwrap(),
        );
        assert!(
            session
                .bind_code_mode_command_approval(
                    &servicing,
                    &origin,
                    "managed-command-provenance",
                    cancelled.clone(),
                )
                .await
                .is_err(),
            "a duplicate call cannot replace another call's lease"
        );
        {
            let active = session.active_turn.lock().await;
            assert!(
                session
                    .code_mode_command_approval_binding(
                        active.as_ref().unwrap(),
                        &origin.sub_id,
                        "another-call",
                    )
                    .is_none()
            );
        }
        for stale in [false, true] {
            let request = tokio::spawn(request_composed_approval(
                Arc::clone(&session),
                Arc::clone(&origin),
                ExecApprovalKind::Command,
                None,
            ));
            let event = events.recv().await.unwrap();
            assert_eq!(event.id, origin.sub_id);
            let EventMsg::ExecApprovalRequest(approval) = event.msg else {
                panic!("expected cross-turn Code Mode approval");
            };
            assert_eq!(approval.turn_id, origin.sub_id);
            if !stale {
                crate::session::approval_test_support::respond_to_approval(
                    &session,
                    &approval,
                    ReviewDecision::Approved,
                )
                .await;
                assert_eq!(request.await.unwrap(), ReviewDecision::Approved);
                continue;
            }
            let mut submission =
                response(&origin, "queued-code-mode-claim", ReviewDecision::Approved);
            let crate::session::submission::SubmissionOp::Protocol(op) = &mut submission.op else {
                unreachable!()
            };
            let Op::ExecApproval { id, .. } = op.as_mut() else {
                unreachable!();
            };
            *id = approval.effective_approval_id().to_owned();
            let claim = session
                .claim_command_approval(&submission)
                .await
                .unwrap()
                .unwrap();
            match revoke {
                "drop" => drop(lease.take()),
                "cancel" => cancelled.cancel(),
                "replace" => {
                    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
                    // Reusing the same context must still reject the old TurnState.
                    start_approval_turn(&session, &servicing, &events).await;
                }
                _ => unreachable!(),
            }
            assert!(
                session
                    .consume_command_approval(
                        &approval.effective_approval_id(),
                        &submission.id,
                        claim,
                    )
                    .await
                    .is_none(),
                "revocation must reject an already queued claim"
            );
            assert_eq!(request.await.unwrap(), ReviewDecision::Abort);
        }
        drop(lease);
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

use codex_analytics::IncompleteReason;
use codex_direct_tool_timing::ToolBatchTiming;
use codex_direct_tool_timing::ToolTimingGuard;
use codex_features::Feature;
use codex_utils_critical_path::CriticalPath;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::tools::handlers::PreparedPermissionRequest;
use codex_protocol::approvals::ExecApprovalKind;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputResponse;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::Session;
use super::command_approval::CommandApproval;
use super::tests::make_session_and_context_with_rx;
use super::turn_context::TurnContext;
use crate::session::step_context::StepContext;
use crate::state::ActiveTurn;
use crate::state::TaskKind;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;

fn start_timing(
    turn: &mut Arc<super::turn_context::TurnContext>,
    enabled: bool,
) -> (Arc<ToolTimingGuard>, Instant) {
    Arc::make_mut(&mut Arc::get_mut(turn).expect("unique test turn").config)
        .features
        .set_enabled(Feature::CriticalPathTiming, enabled)
        .unwrap();
    let start = Instant::now();
    let owner = turn
        .turn_timing_state
        .direct_tool_timings
        .start_turn_direct_call(
            "call-1",
            &turn.sub_id,
            ToolBatchTiming::default(),
            start,
            Some(CriticalPath::default()),
        );
    (owner, start)
}

fn assert_user_wait(owner: &ToolTimingGuard, start: Instant, enabled: bool) {
    let completed = owner.finish().unwrap();
    let totals = completed.path.unwrap().durations(start, completed.ended_at);
    assert_eq!(totals.user_wait > Duration::ZERO, enabled);
}

async fn queue_response(
    session: &Arc<Session>,
    turn: &TurnContext,
    approval_id: &str,
    decision: ReviewDecision,
) -> codex_protocol::error::Result<super::command_approval::QueuedSubmission> {
    let (tx_sub, rx_sub) = async_channel::bounded(/*cap*/ 1);
    let (_tx_event, rx_event) = async_channel::unbounded();
    let io = super::SessionIo {
        tx_sub,
        session: Arc::downgrade(session),
        rx_event,
        submission_admission: Arc::clone(&session.submission_admission),
        agent_status: tokio::sync::watch::channel(
            codex_protocol::protocol::AgentStatus::PendingInit,
        )
        .1,
        session_loop_termination: super::completed_session_loop_termination(),
    };
    io.submit(codex_protocol::protocol::Op::ExecApproval {
        id: approval_id.to_owned(),
        turn_id: Some(turn.sub_id.clone()),
        decision: decision.clone(),
    })
    .await?;
    Ok(rx_sub.recv().await.expect("accepted approval"))
}

async fn respond(
    session: &Arc<Session>,
    turn: &TurnContext,
    approval_id: &str,
    decision: ReviewDecision,
) -> codex_protocol::error::Result<()> {
    let queued = queue_response(session, turn, approval_id, decision.clone()).await?;
    super::handlers::exec_approval(
        session,
        approval_id.to_owned(),
        Some(turn.sub_id.clone()),
        decision,
        &queued.submission.id,
        queued.approval,
    )
    .await;
    Ok(())
}
async fn wait_until_held(pause_state: &mut watch::Receiver<bool>) {
    pause_state
        .wait_for(|paused| *paused)
        .await
        .expect("elicitation service should remain available");
}

async fn wait_until_released(pause_state: &mut watch::Receiver<bool>) {
    pause_state
        .wait_for(|paused| !*paused)
        .await
        .expect("elicitation service should remain available");
}

fn approval_id(event: EventMsg) -> String {
    let EventMsg::ExecApprovalRequest(event) = event else {
        panic!("expected command approval event");
    };
    event.approval_id.expect("fresh opaque approval id")
}

async fn hold_turn(
    session: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    events: &async_channel::Receiver<codex_protocol::protocol::Event>,
) -> Arc<Notify> {
    let finish = Arc::new(Notify::new());
    session
        .spawn_task(
            Arc::clone(turn_context),
            Vec::new(),
            super::tests::HeldStepTask {
                kind: TaskKind::Regular,
                finish: Arc::clone(&finish),
            },
        )
        .await;
    while events.try_recv().is_ok() {}
    finish
}

#[test_case::test_case(true, "call-1"; "capture_on")]
#[test_case::test_case(false, "call-1"; "capture_off")]
#[test_case::test_case(true, "network-prompt"; "distinct_network_prompt_identity")]
#[tokio::test]
async fn command_approval_holds_an_elicitation_until_response(capture: bool, prompt_id: &str) {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    let (timing, timing_start) = start_timing(&mut turn_context, capture);
    let _finish = hold_turn(&session, &turn_context, &events).await;
    let mut pause_state = session.subscribe_elicitation_pause_state();
    let timeout_pause = session.services.elicitations.command_timeouts.subscribe();
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();

    let mut request = Box::pin({
        let prompt_id = prompt_id.to_owned();
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            // Dropping the invocation after approval simulates interruption during setup.
            let mut command = CommandApproval::default();
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    prompt_id,
                    Some("call-1"),
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    Some(&mut command),
                )
                .await
        }
    });

    {
        // Stop setup before it can register a prompt.
        let _turn = session.active_turn.lock().await;
        assert!(request.as_mut().now_or_never().is_none());
        assert!(*pause_state.borrow());
        assert!(!*timeout_pause.borrow());
    }
    let request = tokio::spawn(request);
    let start = events.recv().await.expect("command start");
    assert!(matches!(start.msg, EventMsg::ItemStarted(_)));
    let event = events.recv().await.expect("approval event");
    let codex_protocol::protocol::EventMsg::ExecApprovalRequest(event) = event.msg else {
        panic!("expected command approval event");
    };
    let approval_id = event.approval_id.clone().expect("fresh opaque approval id");
    assert!(*timeout_pause.borrow());
    wait_until_held(&mut pause_state).await;
    respond(
        &session,
        &turn_context,
        &approval_id,
        ReviewDecision::Approved,
    )
    .await
    .expect("approve command");
    assert_eq!(
        request.await.expect("approval task"),
        ReviewDecision::Approved
    );
    assert!(!*timeout_pause.borrow());
    wait_until_released(&mut pause_state).await;
    assert_user_wait(&timing, timing_start, capture);

    let EventMsg::ItemCompleted(event) = events.recv().await.expect("command completion").msg
    else {
        panic!("expected completion after interruption");
    };
    let TurnItem::CommandExecution(item) = event.item else {
        panic!("expected a command");
    };
    assert_eq!(item.status, CommandExecutionStatus::Failed);
}

#[tokio::test]
async fn zero_command_approval_timeout_rejects_without_prompting() {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    Arc::make_mut(
        &mut Arc::get_mut(&mut turn_context)
            .expect("turn context should be uniquely owned")
            .config,
    )
    .approval_timeout_ms = Some(0);
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();

    let decision = session
        .request_command_approval(
            &turn_context,
            ExecApprovalKind::Command,
            crate::guardian::GuardianReviewContext::from(turn_context.clone()).model_context(),
            "call-immediate".to_string(),
            /*timing_call_id*/ None,
            /*approval_id*/ None,
            /*environment_id*/ None,
            vec!["echo".to_string()],
            cwd.into(),
            /*reason*/ None,
            /*network_approval*/ None,
            /*proposed_execpolicy_amendment*/ None,
            /*additional_permissions*/ None,
            /*available_decisions*/ None,
            /*command_environment*/ None,
            /*command_approval*/ None,
        )
        .await;

    assert_eq!(decision, ReviewDecision::TimedOut);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn command_approval_timeout_rejects_and_releases_elicitation() {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    Arc::make_mut(
        &mut Arc::get_mut(&mut turn_context)
            .expect("turn context should be uniquely owned")
            .config,
    )
    .approval_timeout_ms = Some(60_000);
    let _finish = hold_turn(&session, &turn_context, &events).await;
    let mut pause_state = session.subscribe_elicitation_pause_state();
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();
    tokio::time::pause();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "call-timeout".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });

    let event = events.recv().await.expect("approval event");
    let EventMsg::ExecApprovalRequest(event) = event.msg else {
        panic!("expected command approval event");
    };
    assert_eq!(
        event.expires_at_ms,
        Some(event.started_at_ms.saturating_add(60_000))
    );
    wait_until_held(&mut pause_state).await;

    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 60)).await;
    tokio::time::resume();

    assert_eq!(
        request.await.expect("approval task"),
        ReviewDecision::TimedOut
    );
    wait_until_released(&mut pause_state).await;
}

#[tokio::test]
async fn maximum_command_approval_timeout_remains_resolvable() {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    Arc::make_mut(
        &mut Arc::get_mut(&mut turn_context)
            .expect("turn context should be uniquely owned")
            .config,
    )
    .approval_timeout_ms = Some(u64::MAX);
    let _finish = hold_turn(&session, &turn_context, &events).await;
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();
    tokio::time::pause();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "call-maximum-timeout".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });

    let event = events.recv().await.expect("approval event");
    let EventMsg::ExecApprovalRequest(event) = event.msg else {
        panic!("expected command approval event");
    };
    let approval_id = event.approval_id.expect("fresh opaque approval id");
    assert_eq!(event.expires_at_ms, Some(i64::MAX));
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 1)).await;
    assert!(!request.is_finished());

    respond(
        &session,
        &turn_context,
        &approval_id,
        ReviewDecision::Approved,
    )
    .await
    .expect("approve command");
    assert_eq!(
        request.await.expect("approval task"),
        ReviewDecision::Approved
    );
    tokio::time::resume();
}

#[tokio::test]
async fn command_approval_response_before_timeout_wins() {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    Arc::make_mut(
        &mut Arc::get_mut(&mut turn_context)
            .expect("turn context should be uniquely owned")
            .config,
    )
    .approval_timeout_ms = Some(60_000);
    let _finish = hold_turn(&session, &turn_context, &events).await;
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();
    tokio::time::pause();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "call-approved".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });

    let approval_id = approval_id(events.recv().await.expect("approval event").msg);
    respond(
        &session,
        &turn_context,
        &approval_id,
        ReviewDecision::Approved,
    )
    .await
    .expect("approve command");

    assert_eq!(
        request.await.expect("approval task"),
        ReviewDecision::Approved
    );
    tokio::time::resume();
}

#[tokio::test]
async fn claimed_command_approval_survives_ordered_queue_delay() {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    Arc::make_mut(
        &mut Arc::get_mut(&mut turn_context)
            .expect("turn context should be uniquely owned")
            .config,
    )
    .approval_timeout_ms = Some(60_000);
    let _finish = hold_turn(&session, &turn_context, &events).await;
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();
    tokio::time::pause();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "call-claimed".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });

    let approval_id = approval_id(events.recv().await.expect("approval event").msg);
    let queued = queue_response(
        &session,
        &turn_context,
        &approval_id,
        ReviewDecision::Approved,
    )
    .await
    .expect("timely response should enter the ordered queue");
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 60)).await;
    tokio::task::yield_now().await;
    assert!(!request.is_finished());
    super::handlers::exec_approval(
        &session,
        approval_id,
        Some(turn_context.sub_id.clone()),
        ReviewDecision::Approved,
        &queued.submission.id,
        queued.approval,
    )
    .await;
    assert_eq!(
        request.await.expect("approval task"),
        ReviewDecision::Approved
    );
    tokio::time::resume();
}

#[tokio::test]
async fn repeated_command_call_ids_receive_distinct_approval_ids() {
    let (session, turn_context, events) = make_session_and_context_with_rx().await;
    let _finish = hold_turn(&session, &turn_context, &events).await;
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();

    let first_request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        let cwd = cwd.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "duplicate-call".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string(), "first".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });
    let first_event = events.recv().await.expect("first approval event");
    let EventMsg::ExecApprovalRequest(first_event) = first_event.msg else {
        panic!("expected first approval event");
    };

    let second_request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "duplicate-call".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string(), "second".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });
    let second_event = events.recv().await.expect("second approval event");
    let EventMsg::ExecApprovalRequest(second_event) = second_event.msg else {
        panic!("expected second approval event");
    };
    assert_ne!(first_event.approval_id, second_event.approval_id);
    respond(
        &session,
        &turn_context,
        second_event
            .approval_id
            .as_deref()
            .expect("opaque approval id"),
        ReviewDecision::Approved,
    )
    .await
    .expect("approve second command");
    assert_eq!(
        second_request.await.expect("second approval task"),
        ReviewDecision::Approved
    );
    respond(
        &session,
        &turn_context,
        first_event
            .approval_id
            .as_deref()
            .expect("opaque approval id"),
        ReviewDecision::Approved,
    )
    .await
    .expect("approve first command");
    assert_eq!(
        first_request.await.expect("first approval task"),
        ReviewDecision::Approved
    );
}

#[tokio::test]
async fn command_approval_response_after_timeout_is_ignored() {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    Arc::make_mut(
        &mut Arc::get_mut(&mut turn_context)
            .expect("turn context should be uniquely owned")
            .config,
    )
    .approval_timeout_ms = Some(60_000);
    let _finish = hold_turn(&session, &turn_context, &events).await;
    #[allow(deprecated)]
    let cwd = turn_context.cwd.clone();
    tokio::time::pause();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_command_approval(
                    &turn_context,
                    ExecApprovalKind::Command,
                    crate::guardian::GuardianReviewContext::from(turn_context.clone())
                        .model_context(),
                    "call-late".to_string(),
                    /*timing_call_id*/ None,
                    /*approval_id*/ None,
                    /*environment_id*/ None,
                    vec!["echo".to_string()],
                    cwd.into(),
                    /*reason*/ None,
                    /*network_approval*/ None,
                    /*proposed_execpolicy_amendment*/ None,
                    /*additional_permissions*/ None,
                    /*available_decisions*/ None,
                    /*command_environment*/ None,
                    /*command_approval*/ None,
                )
                .await
        }
    });

    let approval_id = approval_id(events.recv().await.expect("approval event").msg);
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 60)).await;
    assert!(
        respond(
            &session,
            &turn_context,
            &approval_id,
            ReviewDecision::Approved
        )
        .await
        .is_err()
    );

    assert_eq!(
        request.await.expect("approval task"),
        ReviewDecision::TimedOut
    );
    tokio::time::resume();
}

#[test_case::test_case(true; "capture_on")]
#[test_case::test_case(false; "capture_off")]
#[tokio::test]
async fn patch_approval_holds_an_elicitation_until_response(capture: bool) {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    let (timing, timing_start) = start_timing(&mut turn_context, capture);
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    let mut pause_state = session.subscribe_elicitation_pause_state();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_patch_approval(
                    turn_context.as_ref(),
                    "call-1".to_string(),
                    HashMap::new(),
                    /*reason*/ None,
                    /*grant_root*/ None,
                )
                .await
        }
    });

    events.recv().await.expect("approval event");
    wait_until_held(&mut pause_state).await;
    session
        .notify_approval("call-1", ReviewDecision::Approved)
        .await;
    request.await.expect("approval task");
    wait_until_released(&mut pause_state).await;
    assert_user_wait(&timing, timing_start, capture);
}

#[test_case::test_case(true; "capture_on")]
#[test_case::test_case(false; "capture_off")]
#[tokio::test]
async fn permission_request_holds_an_elicitation_until_response(capture: bool) {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    let (timing, timing_start) = start_timing(&mut turn_context, capture);
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    let mut pause_state = session.subscribe_elicitation_pause_state();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            let environment = turn_context
                .initial_environments
                .primary()
                .expect("primary environment")
                .selection();
            session
                .request_permissions_for_environment(
                    &StepContext::for_test(Arc::clone(&turn_context)),
                    "call-1".to_string(),
                    PreparedPermissionRequest {
                        environment_id: environment.environment_id,
                        reason: None,
                        permissions: RequestPermissionProfile::default(),
                    },
                    CancellationToken::new(),
                )
                .await
        }
    });

    events.recv().await.expect("permission request event");
    wait_until_held(&mut pause_state).await;
    session
        .notify_request_permissions_response(
            "call-1",
            RequestPermissionsResponse {
                permissions: RequestPermissionProfile::default(),
                scope: PermissionGrantScope::Turn,
                strict_auto_review: false,
            },
        )
        .await;
    request.await.expect("permission request task");
    wait_until_released(&mut pause_state).await;
    assert_user_wait(&timing, timing_start, capture);
}

#[test_case::test_case(true, true, false; "blocking")]
#[test_case::test_case(true, false, false; "nonblocking_ui_label")]
#[test_case::test_case(true, true, true; "cancelled")]
#[test_case::test_case(false, true, false; "capture_off")]
#[tokio::test]
async fn request_user_input_holds_an_elicitation_until_response(
    capture: bool,
    blocking: bool,
    cancel: bool,
) {
    let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
    let (timing, timing_start) = start_timing(&mut turn_context, capture);
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    let mut pause_state = session.subscribe_elicitation_pause_state();

    let request = tokio::spawn({
        let session = session.clone();
        let turn_context = turn_context.clone();
        async move {
            session
                .request_user_input(
                    turn_context.as_ref(),
                    "call-1".to_string(),
                    RequestUserInputArgs {
                        questions: Vec::new(),
                        is_blocking: blocking,
                        auto_resolution_ms: None,
                    },
                )
                .await
        }
    });

    events.recv().await.expect("request user input event");
    wait_until_held(&mut pause_state).await;

    if cancel {
        request.abort();
        assert!(matches!(request.await, Err(error) if error.is_cancelled()));
        wait_until_released(&mut pause_state).await;
        assert_user_wait(&timing, timing_start, capture);
        return;
    }
    let response = RequestUserInputResponse {
        answers: HashMap::new(),
    };
    session
        .notify_user_input_response(&turn_context.sub_id, response)
        .await;

    request.await.expect("request user input task");
    wait_until_released(&mut pause_state).await;
    assert_user_wait(&timing, timing_start, capture);
}

#[test_case::test_case(true; "enabled_unowned_wait_is_incomplete")]
#[test_case::test_case(false; "disabled_unowned_wait_is_unchanged")]
#[tokio::test]
async fn unowned_human_wait_does_not_claim_a_complete_path(capture: bool) {
    let (session, mut turn_context, _rx) = make_session_and_context_with_rx().await;
    let (_tool_timing, _) = start_timing(&mut turn_context, capture);
    turn_context.turn_timing_state.enable_critical_path();
    turn_context
        .turn_timing_state
        .mark_turn_started(Instant::now())
        .await;
    assert!(
        turn_context
            .turn_timing_state
            .snapshot_path(Instant::now())
            .is_some()
    );
    assert!(
        session
            .user_wait_timing_owner(&turn_context, Some("unknown-call"))
            .is_none()
    );
    assert!(
        session
            .start_user_wait_timing(&turn_context, /*owner*/ None)
            .is_none()
    );
    assert_eq!(
        turn_context
            .turn_timing_state
            .snapshot_path(Instant::now())
            .is_none(),
        capture
    );
    assert_eq!(
        turn_context.turn_timing_state.incomplete_reasons().first(),
        capture.then_some(&IncompleteReason::UnattributedUserWait)
    );
}

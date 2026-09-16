use codex_core::TurnInputRequest;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStopInput;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acknowledged_shutdown_persists_interruption_and_releases_writer_lease() {
    let server = start_mock_server().await;
    mount_response_once(
        &server,
        sse_response(sse(vec![
            ev_response_created("shutdown-response"),
            ev_completed("shutdown-response"),
        ]))
        .set_delay(Duration::from_secs(60)),
    )
    .await;
    let test = test_codex()
        .build_with_auto_env(&server)
        .await
        .expect("start thread");
    let thread_id = test.session_configured.thread_id;
    assert!(
        test.thread_store
            .reserve_thread_writers(vec![thread_id])
            .await
            .is_err(),
        "live runtime holds its writer lease"
    );
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "persist this turn before stopping".to_string(),
            text_elements: Vec::new(),
        }]))
        .await
        .expect("start active turn");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    let (first, second) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            test.codex.shutdown_durably_and_wait(),
            test.codex.shutdown_durably_and_wait()
        )
    })
    .await
    .expect("durable shutdown completes");
    first.expect("first waiter");
    second.expect("concurrent waiter");
    test.codex
        .shutdown_durably_and_wait()
        .await
        .expect("shutdown remains acknowledged after loop termination");
    assert!(test.codex.submit(Op::Interrupt).await.is_err());
    let _reservation = test
        .thread_store
        .reserve_thread_writers(vec![thread_id])
        .await
        .expect("shutdown acknowledgement releases the writer lease");
    let rollout = tokio::fs::read_to_string(test.codex.rollout_path().expect("rollout"))
        .await
        .expect("read durable history");
    let aborted_turns = rollout
        .lines()
        .map(|line| codex_rollout::parse_rollout_line(line).expect("parse history"))
        .filter(|line| {
            matches!(
                line.item,
                RolloutItem::EventMsg {
                    event: EventMsg::TurnAborted(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(aborted_turns, 1);
}

#[derive(Default)]
struct TurnStopGate {
    entered: CancellationToken,
    release: CancellationToken,
}

impl TurnLifecycleContributor for TurnStopGate {
    fn on_turn_stop<'a>(&'a self, _input: TurnStopInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            self.entered.cancel();
            self.release.cancelled().await;
        })
    }
}

#[tokio::test]
async fn durable_shutdown_waits_for_a_v1_turn_already_publishing_its_terminal() -> anyhow::Result<()>
{
    let server = start_mock_server().await;
    mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
    let gate = Arc::new(TurnStopGate::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_lifecycle_contributor(gate.clone());
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.features.enable(Feature::Collab).expect("enable V1");
            config
                .features
                .disable(Feature::MultiAgentV2)
                .expect("disable V2");
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "finish this turn".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), gate.entered.cancelled()).await?;

    let mut shutdown = Box::pin(test.codex.shutdown_durably_and_wait());
    assert!(
        tokio::time::timeout(Duration::from_millis(/*millis*/ 200), &mut shutdown)
            .await
            .is_err(),
        "the detached terminal publisher still owns its turn"
    );
    gate.release.cancel();
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), shutdown).await??;
    let path = test.codex.rollout_path().expect("rollout");
    let (items, _, errors) = codex_rollout::RolloutRecorder::load_rollout_items(&path).await?;
    assert_eq!(errors, 0);
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item.event_msg(), Some(EventMsg::TurnComplete(_))))
            .count(),
        1,
    );
    Ok(())
}

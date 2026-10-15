use super::InputQueue;
use crate::PendingAgentMessage;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::agent_communication::MessageDelivery;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::InterAgentCommunication;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn shutdown_drains_tracked_reports_and_terminal_results_without_consuming_other_mail() {
    let queue = InputQueue::new();
    let worker = AgentPath::root().join("worker").expect("worker path");
    let sender = ThreadId::new();
    let recipient = ThreadId::new();
    let writes = Arc::new(AtomicUsize::default());
    let mail = |text: &str, kind, counter| {
        PendingAgentMessage::new(
            InterAgentCommunication::new(
                worker.clone(),
                AgentPath::root(),
                Vec::new(),
                text.to_owned(),
                /*trigger_turn*/ false,
            ),
            Some(MessageDelivery::publish(
                &AgentCommunicationContext::new(kind, sender),
                &[],
                counter,
            )),
        )
    };
    let before = mail("before", AgentCommunicationKind::Message, None);
    let report = mail(
        "report",
        AgentCommunicationKind::ParentMessage,
        Some(&writes),
    );
    let untracked = mail("untracked", AgentCommunicationKind::ParentMessage, None);
    let terminal = mail("terminal", AgentCommunicationKind::Result, None);
    let after = mail("after", AgentCommunicationKind::Message, None);
    for message in [&before, &report, &untracked, &terminal, &after] {
        queue
            .enqueue_mailbox_communication(message.clone(), Default::default())
            .await;
    }

    let mut drained = queue.drain_shutdown_results().await;
    assert_eq!(drained, [report, terminal]);
    assert!(queue.drain_shutdown_results().await.is_empty());
    assert_eq!(
        queue
            .drain_mailbox()
            .await
            .into_iter()
            .map(|mail| mail.communication)
            .collect::<Vec<_>>(),
        [before, untracked, after],
    );

    assert_eq!(writes.load(Ordering::Acquire), 1);
    let report = drained.remove(0);
    report.consumed(recipient).expect("report write").confirm();
    assert!(report.consumed(recipient).is_none());
    assert_eq!(writes.load(Ordering::Acquire), 0);
}

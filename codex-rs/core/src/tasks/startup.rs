use crate::session::session::Session;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Notify;

/// Settles an admitted queue entry even when its task future is never polled or panics.
pub(super) struct TaskInputReceiptGuard {
    pub(super) session: Arc<Session>,
    pub(super) turn_id: String,
}

impl Drop for TaskInputReceiptGuard {
    fn drop(&mut self) {
        self.session.settle_queued_input_persistence(
            &self.turn_id,
            Err(codex_protocol::error::CodexErr::InvalidRequest(
                "admitted task ended without a prompt persistence receipt; do not resubmit"
                    .to_string(),
            )),
        );
    }
}

#[derive(Default)]
pub(crate) struct TaskStartupState {
    complete: AtomicBool,
    changed: Notify,
}

impl TaskStartupState {
    pub(crate) fn complete(&self) {
        if !self.complete.swap(true, Ordering::AcqRel) {
            // One abort path owns a running task. `notify_one` retains a permit when completion
            // races the waiter's first poll, while `notify_waiters` would lose that wake.
            self.changed.notify_one();
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    pub(crate) async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            if self.is_complete() {
                return;
            }
            changed.await;
        }
    }
}

pub(super) struct TaskStartupCompletionGuard(Arc<TaskStartupState>);

impl TaskStartupCompletionGuard {
    pub(super) fn new(startup: Arc<TaskStartupState>) -> Self {
        Self(startup)
    }
}

impl Drop for TaskStartupCompletionGuard {
    fn drop(&mut self) {
        self.0.complete();
    }
}

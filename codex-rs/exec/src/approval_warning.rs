//! Explain how exec handles approvals when the effective settings call for a human.

use codex_app_server_protocol::ApprovalsReviewer;
use codex_app_server_protocol::AskForApproval;

pub(super) fn warn_if_human_approval(policy: AskForApproval, reviewer: ApprovalsReviewer) {
    // Even with every granular category disabled, a dangerous command can
    // require approval to run within the existing sandbox.
    if reviewer != ApprovalsReviewer::User || policy == AskForApproval::Never {
        return;
    }
    eprintln!(
        "WARNING: This thread is configured to ask a human for approval. \
         `codex exec` runs non-interactively and immediately rejects approval requests it receives.\n\
         - To review requests yourself, run this turn from the TUI."
    );
}

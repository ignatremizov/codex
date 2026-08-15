//! Typed routing of observed input without weakening the strict model-tool adapter.

use super::Session;
use super::SessionIo;
use super::Submission;
use super::SubmissionOp;
use super::WithTurnExtensionData;
use super::new_submission_id;
use super::response_observation::InputTurnAdmissionResolution;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::TurnInputMode;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_user_input::ResolvedUserInput;
use tokio::sync::oneshot;

#[cfg(test)]
#[path = "observed_input_tests.rs"]
mod tests;

pub(crate) enum ObservedTurnInputSubmission {
    Admitted {
        submission_id: String,
        resolution: InputTurnAdmissionResolution,
    },
    NotSubmitted {
        reason: NotSubmittedReason,
    },
    AdmittedWithoutObservation {
        submission_id: String,
        target_turn_id: String,
        warning: String,
    },
    Indeterminate {
        submission_id: String,
        warning: String,
    },
}

impl SessionIo {
    /// Returns the routing result and, only for accepted work, the exact response cursor.
    ///
    /// The mode travels with the queued operation. Dropping this result waiter cannot change an
    /// idle-only request into a steer or retract input already accepted by Core.
    pub(crate) async fn submit_observed_turn_input(
        &self,
        session: &Session,
        request: impl Into<WithTurnExtensionData<TurnInputRequest<ResolvedUserInput>>>,
        mode: TurnInputMode,
        residency_guard: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> CodexResult<ObservedTurnInputSubmission> {
        if !self
            .session
            .upgrade()
            .is_some_and(|target| std::ptr::eq(target.as_ref(), session))
        {
            return Err(CodexErr::InvalidRequest(
                "input admission belongs to another session".to_string(),
            ));
        }
        let submission_id = new_submission_id();
        let admission = session.register_input_turn_admission(submission_id.clone());
        let (reply, routing) = oneshot::channel();
        let WithTurnExtensionData {
            mut request,
            turn_extension_init,
        } = request.into();
        let trace = request.trace.take();
        self.submit_with_id(Box::new(Submission {
            message_delivery: None,
            id: submission_id.clone(),
            op: SubmissionOp::TurnInput {
                request: Box::new(request),
                mode,
                reply,
            },
            trace,
            turn_extension_init,
            parent_turn_id: None,
            root_turn_id: None,
            residency_guard,
        }))
        .await?;
        let routing = match routing.await {
            Ok(Ok(routing)) => routing,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                let warning = "input routing receipt was lost after enqueue; do not resubmit; reload required".to_string();
                session.quarantine_history(warning.clone());
                return Ok(ObservedTurnInputSubmission::Indeterminate {
                    submission_id,
                    warning,
                });
            }
        };
        match routing {
            TurnInputSubmission::Accepted => {
                let warning = "input accepted without an exact target-turn receipt; do not resubmit; reload required".to_string();
                session.quarantine_history(warning.clone());
                Ok(ObservedTurnInputSubmission::Indeterminate {
                    submission_id,
                    warning,
                })
            }
            TurnInputSubmission::NotSubmitted { reason } => {
                Ok(ObservedTurnInputSubmission::NotSubmitted { reason })
            }
            TurnInputSubmission::Started {
                turn_id,
                root_turn_id,
            }
            | TurnInputSubmission::Steered {
                turn_id,
                root_turn_id,
            } => {
                let detail = match admission.recv().await {
                    Some(Ok(resolution))
                        if resolution.target_turn_id == turn_id
                            && resolution.root_turn_id == root_turn_id =>
                    {
                        return Ok(ObservedTurnInputSubmission::Admitted {
                            submission_id,
                            resolution,
                        });
                    }
                    Some(Ok(_)) => "admission receipt belonged to another turn".to_string(),
                    Some(Err(error)) => error.to_string(),
                    None => "admission receipt was lost".to_string(),
                };
                let warning = format!(
                    "input accepted by turn {turn_id}, but response observation failed: {detail}; do not resubmit; reload required"
                );
                session.quarantine_history(warning.clone());
                Ok(ObservedTurnInputSubmission::AdmittedWithoutObservation {
                    submission_id,
                    target_turn_id: turn_id,
                    warning,
                })
            }
        }
    }
}

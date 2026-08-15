//! Converts agent messages and orders acceptance against the captured recipient runtime.
//! Queue-only mail for locally evicted agents stays unloaded; reload publication and
//! replacement registrations cannot redirect an already captured submission.

use super::LocalAgentControl;
use super::non_empty_task_message;
use crate::TurnStartOptions;
use crate::agent::types::AgentMessage;
use crate::agent::types::MessageDeliveryMode;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::agent_communication::MessageDelivery;
use crate::codex_thread::CodexThread;
use crate::context::ContextualUserFragment;
use crate::context::InterAgentMessage;
use crate::context::InterAgentMessageType;
use crate::thread_manager::ThreadManagerState;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use std::sync::Arc;

impl AgentMessage {
    pub(crate) fn into_communication(
        self,
        author: AgentPath,
        recipient: AgentPath,
        mode: MessageDeliveryMode,
    ) -> InterAgentCommunication {
        let (trigger_turn, message_type) = match mode {
            MessageDeliveryMode::QueueOnly => (false, InterAgentMessageType::Message),
            MessageDeliveryMode::WakeWorker => {
                (!recipient.is_root(), InterAgentMessageType::Message)
            }
            MessageDeliveryMode::TriggerTurn => (true, InterAgentMessageType::NewTask),
        };
        match self {
            Self::Encrypted(message) => InterAgentCommunication::new_encrypted(
                author,
                recipient,
                Vec::new(),
                message,
                trigger_turn,
            ),
            Self::EncryptedWithAudit {
                encrypted_content,
                audit_content,
            } => {
                let mut communication = InterAgentCommunication::new_encrypted(
                    author,
                    recipient,
                    Vec::new(),
                    encrypted_content,
                    trigger_turn,
                );
                communication.content = audit_content;
                communication
            }
            Self::Plaintext(message) => {
                let content = InterAgentMessage::new(
                    message_type,
                    recipient.clone(),
                    author.clone(),
                    message,
                )
                .render()
                .into_text()
                .unwrap_or_default();
                InterAgentCommunication::new(author, recipient, Vec::new(), content, trigger_turn)
            }
        }
    }
}

/// Distinguishes a captured live runtime from a queue-only unloaded recipient.
pub(super) enum CapturedRecipient {
    Loaded(Arc<CodexThread>),
    Unloaded,
}

impl LocalAgentControl {
    pub(crate) async fn send_inter_agent_communication(
        &self,
        agent_id: ThreadId,
        communication: InterAgentCommunication,
        agent_communication_context: AgentCommunicationContext,
        start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let recipient = match state.threads.read().await.get(&agent_id).cloned() {
            Some(thread) => CapturedRecipient::Loaded(thread),
            None if !communication.trigger_turn => CapturedRecipient::Unloaded,
            None => return Err(CodexErr::ThreadNotFound(agent_id)),
        };
        if communication.trigger_turn
            && let CapturedRecipient::Loaded(thread) = &recipient
        {
            thread
                .ensure_execution_capacity_for_turn_start(self)
                .await?;
        }
        self.send_inter_agent_communication_after_capacity_check(
            agent_id,
            &state,
            recipient,
            communication,
            agent_communication_context,
            start_options,
        )
        .await
    }

    pub(super) async fn send_inter_agent_communication_after_capacity_check(
        &self,
        agent_id: ThreadId,
        state: &Arc<ThreadManagerState>,
        recipient: CapturedRecipient,
        communication: InterAgentCommunication,
        context: AgentCommunicationContext,
        start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        self.submit_inter_agent_communication(
            agent_id,
            state,
            recipient,
            communication,
            context,
            start_options,
        )
        .await
    }

    async fn submit_inter_agent_communication(
        &self,
        agent_id: ThreadId,
        state: &Arc<ThreadManagerState>,
        recipient: CapturedRecipient,
        communication: InterAgentCommunication,
        context: AgentCommunicationContext,
        start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        let submission = self.runtime.registry.mailbox_submission(agent_id);
        let _submission_permit = Arc::clone(&submission.semaphore)
            .acquire_owned()
            .await
            .map_err(|err| {
                CodexErr::Fatal(format!("mailbox submission semaphore closed: {err}"))
            })?;
        let observers = state.extensions.message_lifecycle_contributors();
        #[cfg(test)]
        let terminal_result = context.kind == AgentCommunicationKind::Result;
        #[cfg(not(test))]
        let terminal_result = false;
        let publish = || {
            MessageDelivery::publish(
                &context,
                observers,
                (terminal_result || context.kind == AgentCommunicationKind::ParentMessage)
                    .then_some(&self.runtime.unconfirmed_results),
            )
        };
        let last_task_message = context
            .updates_last_task_message()
            .then(|| non_empty_task_message(communication.content.clone()));
        let log = crate::agent_communication::logging_enabled().then(|| {
            (
                communication.content.clone(),
                communication.encrypted_content.is_some(),
            )
        });
        let (thread, terminal_pin) = {
            // Hold the map through queue-only acceptance so reload cannot redirect the message.
            let threads = state.threads.read().await;
            let current = threads.get(&agent_id);
            let same_recipient = match (&recipient, current) {
                (CapturedRecipient::Loaded(captured), Some(current)) => {
                    Arc::ptr_eq(captured, current)
                }
                (CapturedRecipient::Unloaded, None) => true,
                _ => false,
            };
            if !same_recipient
                || !self
                    .runtime
                    .registry
                    .submission_is_current(agent_id, &submission)
            {
                return Err(CodexErr::ThreadNotFound(agent_id));
            }
            let terminal_pin = current
                .filter(|_| terminal_result)
                .and_then(|thread| Arc::clone(&thread.residency_gate).try_read_owned().ok());
            if !communication.trigger_turn
                && (current.is_none() || (terminal_result && terminal_pin.is_none()))
            {
                let _membership = (!terminal_result)
                    .then(|| self.runtime.admit_start())
                    .transpose()?;
                if current.is_none() {
                    self.runtime.ensure_agent_known(agent_id)?;
                }
                let submission_id = uuid::Uuid::now_v7().to_string();
                self.runtime.mailboxes.enqueue(
                    agent_id,
                    Some(submission_id.clone()),
                    vec![crate::PendingAgentMessage::new(
                        communication,
                        Some(publish()),
                    )],
                )?;
                if let Some(last_task_message) = last_task_message {
                    self.runtime.registry.update_last_task_message(
                        agent_id,
                        &submission,
                        last_task_message,
                    );
                }
                drop(threads);
                if let Some((content, encrypted)) = log {
                    crate::agent_communication::emit_agent_communication_send(
                        &submission_id,
                        &context,
                        &content,
                        encrypted,
                        agent_id,
                    );
                }
                return Ok(submission_id);
            }
            (
                current.cloned().ok_or(CodexErr::ThreadNotFound(agent_id))?,
                terminal_pin,
            )
        };
        let pin = match terminal_pin {
            Some(pin) => {
                self.runtime.touch_v2_recipient(&thread);
                Some(pin)
            }
            None => self.runtime.pin_v2_residency(&thread).await?,
        };
        // Loaded recipients retain submission ordering with follow-ups and interrupts.
        let (parent_turn_id, root_turn_id) = if communication.trigger_turn {
            (
                start_options.parent_turn_id.clone(),
                start_options.root_turn_id.clone(),
            )
        } else {
            (None, None)
        };
        let result = self
            .handle_thread_request_result(
                &thread,
                state,
                state
                    .send_pinned_op(
                        &thread,
                        Op::InterAgentCommunication {
                            communication,
                            start_options,
                        },
                        parent_turn_id,
                        root_turn_id,
                        pin,
                        Some(publish()),
                    )
                    .await,
            )
            .await;
        if let (Some((content, encrypted)), Ok(communication_id)) = (log, result.as_ref()) {
            crate::agent_communication::emit_agent_communication_send(
                communication_id,
                &context,
                &content,
                encrypted,
                agent_id,
            );
        }
        if result.is_ok()
            && let Some(last_task_message) = last_task_message
        {
            self.runtime.registry.update_last_task_message(
                agent_id,
                &submission,
                last_task_message,
            );
        }
        result
    }
}

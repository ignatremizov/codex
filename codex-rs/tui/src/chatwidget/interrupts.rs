//! Queue prompt overlays, tool activity, and asynchronous agent presentation during streaming.

use std::collections::VecDeque;

use crate::app::app_server_requests::ResolvedAppServerRequest;
use crate::approval_events::ApplyPatchApprovalRequestEvent;
use crate::approval_events::ExecApprovalRequestEvent;
use crate::bottom_pane::PermissionsApprovalRequest;
use crate::bottom_pane::UserInputRequest;
use codex_app_server_protocol::McpServerElicitationRequestParams;
use codex_app_server_protocol::RequestId as AppServerRequestId;
use codex_app_server_protocol::ThreadItemPayload;

use super::ChatWidget;

#[derive(Debug)]
pub(crate) enum QueuedInterrupt {
    ExecApproval(ExecApprovalRequestEvent),
    ApplyPatchApproval(ApplyPatchApprovalRequestEvent),
    Elicitation {
        request_id: AppServerRequestId,
        params: McpServerElicitationRequestParams,
    },
    RequestPermissions(PermissionsApprovalRequest),
    RequestUserInput(UserInputRequest),
    ItemStarted(ThreadItemPayload),
    ItemCompleted(ThreadItemPayload),
    /// A rendered presentation only; authored assistant messages and own tool calls stay separate.
    AgentNotice(Box<dyn crate::history_cell::HistoryCell>),
}

#[derive(Default)]
pub(crate) struct InterruptManager {
    queue: VecDeque<QueuedInterrupt>,
}

impl InterruptManager {
    pub(crate) fn new() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Excludes lifecycle events that never claim protected interactive input.
    pub(crate) fn has_pending_prompt(&self) -> bool {
        self.queue.iter().any(|interrupt| {
            matches!(
                interrupt,
                QueuedInterrupt::ExecApproval(_)
                    | QueuedInterrupt::ApplyPatchApproval(_)
                    | QueuedInterrupt::Elicitation { .. }
                    | QueuedInterrupt::RequestPermissions(_)
                    | QueuedInterrupt::RequestUserInput(_)
            )
        })
    }

    /// Excludes agent presentation notices that do not claim interactive input or
    /// belong to an active execution write cycle.
    pub(crate) fn has_pending_lifecycle_or_prompt(&self) -> bool {
        self.queue
            .iter()
            .any(|interrupt| !matches!(interrupt, QueuedInterrupt::AgentNotice(_)))
    }

    pub(crate) fn push_exec_approval(&mut self, ev: ExecApprovalRequestEvent) {
        self.queue.push_back(QueuedInterrupt::ExecApproval(ev));
    }

    pub(crate) fn push_apply_patch_approval(&mut self, ev: ApplyPatchApprovalRequestEvent) {
        self.queue
            .push_back(QueuedInterrupt::ApplyPatchApproval(ev));
    }

    pub(crate) fn push_elicitation(
        &mut self,
        request_id: AppServerRequestId,
        params: McpServerElicitationRequestParams,
    ) {
        self.queue
            .push_back(QueuedInterrupt::Elicitation { request_id, params });
    }

    pub(crate) fn push_request_permissions(&mut self, ev: PermissionsApprovalRequest) {
        self.queue
            .push_back(QueuedInterrupt::RequestPermissions(ev));
    }

    pub(crate) fn push_user_input(&mut self, ev: UserInputRequest) {
        self.queue.push_back(QueuedInterrupt::RequestUserInput(ev));
    }

    pub(crate) fn push_item_started(&mut self, item: ThreadItemPayload) {
        self.queue.push_back(QueuedInterrupt::ItemStarted(item));
    }

    pub(crate) fn push_item_completed(&mut self, item: ThreadItemPayload) {
        self.queue.push_back(QueuedInterrupt::ItemCompleted(item));
    }

    pub(super) fn has_item_completion(&self, id: &str) -> bool {
        self.queue
            .iter()
            .any(|queued| matches!(queued, QueuedInterrupt::ItemCompleted(item) if item.id() == id))
    }

    pub(crate) fn push_agent_notice(&mut self, cell: Box<dyn crate::history_cell::HistoryCell>) {
        self.queue.push_back(QueuedInterrupt::AgentNotice(cell));
    }

    /// Settle background activity at turn end without opening queued prompts.
    pub(crate) fn flush_activity(&mut self, chat: &mut ChatWidget) {
        let mut pending_prompts = VecDeque::new();
        while let Some(queued) = self.queue.pop_front() {
            match queued {
                QueuedInterrupt::ItemStarted(item) => chat.handle_queued_item_started_now(item),
                QueuedInterrupt::ItemCompleted(item) => {
                    chat.handle_queued_item_completed_now(item);
                }
                prompt => pending_prompts.push_back(prompt),
            }
        }
        self.queue = pending_prompts;
    }

    /// End-of-turn cleanup must publish notices without opening queued prompts or tool activity.
    pub(crate) fn flush_agent_notices(&mut self, chat: &mut ChatWidget) {
        if !self
            .queue
            .iter()
            .any(|event| matches!(event, QueuedInterrupt::AgentNotice(_)))
        {
            return;
        }
        if chat.stream_controller.is_some() {
            chat.flush_answer_stream_with_separator();
        }
        let mut remaining = VecDeque::new();
        while let Some(event) = self.queue.pop_front() {
            match event {
                QueuedInterrupt::AgentNotice(cell) => chat.add_boxed_history(cell),
                other @ (QueuedInterrupt::ExecApproval(_)
                | QueuedInterrupt::ApplyPatchApproval(_)
                | QueuedInterrupt::Elicitation { .. }
                | QueuedInterrupt::RequestPermissions(_)
                | QueuedInterrupt::RequestUserInput(_)
                | QueuedInterrupt::ItemStarted(_)
                | QueuedInterrupt::ItemCompleted(_)) => remaining.push_back(other),
            }
        }
        self.queue = remaining;
        chat.request_redraw();
    }

    pub(crate) fn remove_resolved_prompt(&mut self, request: &ResolvedAppServerRequest) -> bool {
        if !self.has_pending_prompt() {
            return false;
        }
        let original_len = self.queue.len();
        self.queue
            .retain(|queued| !queued.matches_resolved_prompt(request));
        self.queue.len() != original_len
    }

    pub(crate) fn flush_all(&mut self, chat: &mut ChatWidget) {
        let mut deferred_notices = VecDeque::new();
        while let Some(q) = self.queue.pop_front() {
            match q {
                QueuedInterrupt::ExecApproval(ev) => chat.handle_exec_approval_now(ev),
                QueuedInterrupt::ApplyPatchApproval(ev) => chat.handle_apply_patch_approval_now(ev),
                QueuedInterrupt::Elicitation { request_id, params } => {
                    chat.handle_elicitation_request_now(request_id, params);
                }
                QueuedInterrupt::RequestPermissions(ev) => chat.handle_request_permissions_now(ev),
                QueuedInterrupt::RequestUserInput(ev) => chat.handle_request_user_input_now(ev),
                QueuedInterrupt::ItemStarted(item) => chat.handle_queued_item_started_now(item),
                QueuedInterrupt::ItemCompleted(item) => {
                    chat.handle_queued_item_completed_now(item);
                }
                notice @ QueuedInterrupt::AgentNotice(_) if chat.is_streaming_final_answer() => {
                    deferred_notices.push_back(notice)
                }
                QueuedInterrupt::AgentNotice(cell) => chat.add_boxed_history(cell),
            }
        }
        self.queue = deferred_notices;
    }
}

impl QueuedInterrupt {
    fn matches_resolved_prompt(&self, request: &ResolvedAppServerRequest) -> bool {
        match self {
            QueuedInterrupt::ExecApproval(ev) => {
                matches!(request, ResolvedAppServerRequest::ExecApproval { id, .. }
                    if ev.effective_approval_id() == id.as_str())
            }
            QueuedInterrupt::ApplyPatchApproval(ev) => {
                matches!(request, ResolvedAppServerRequest::FileChangeApproval { id, .. }
                    if ev.call_id == id.as_str())
            }
            QueuedInterrupt::Elicitation { request_id, params } => {
                matches!(request, ResolvedAppServerRequest::McpElicitation {
                    server_name,
                    request_id: resolved_request_id,
                } if params.server_name == server_name.as_str() && request_id == resolved_request_id)
            }
            QueuedInterrupt::RequestPermissions(ev) => {
                matches!(request, ResolvedAppServerRequest::PermissionsApproval { request_id, .. }
                    if &ev.request_id == request_id)
            }
            QueuedInterrupt::RequestUserInput(ev) => {
                matches!(request, ResolvedAppServerRequest::UserInput { request_id }
                    if &ev.request_id == request_id)
            }
            QueuedInterrupt::ItemStarted(_)
            | QueuedInterrupt::ItemCompleted(_)
            | QueuedInterrupt::AgentNotice(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::approval_events::ExecApprovalRequestEvent;
    use codex_app_server_protocol::CommandExecutionSource;
    use codex_app_server_protocol::CommandExecutionStatus;
    use codex_app_server_protocol::ThreadItemPayload;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use pretty_assertions::assert_eq;

    use super::*;

    fn user_input(request_id: &str) -> UserInputRequest {
        UserInputRequest {
            request_id: AppServerRequestId::String(request_id.to_string()),
            thread_id: codex_protocol::ThreadId::new(),
            questions: Vec::new(),
            is_blocking: true,
        }
    }

    fn exec_approval(call_id: &str, approval_id: Option<&str>) -> ExecApprovalRequestEvent {
        ExecApprovalRequestEvent {
            kind: Default::default(),
            call_id: call_id.to_string(),
            approval_id: approval_id.map(str::to_string),
            turn_id: "turn".to_string(),
            environment_id: None,
            started_at_ms: 0,
            expires_at_ms: None,
            received_at: std::time::Instant::now(),
            command: vec!["true".to_string()],
            cwd: AbsolutePathBuf::current_dir().expect("current dir"),
            reason: None,
            network_approval_context: None,
            proposed_execpolicy_amendment: None,
            proposed_network_policy_amendments: None,
            additional_permissions: None,
            available_decisions: None,
        }
    }

    fn command_execution(call_id: &str) -> ThreadItemPayload {
        ThreadItemPayload::CommandExecution {
            model_context: None,
            sandbox_type: None,
            id: call_id.to_string(),
            command: "true".to_string(),
            cwd: AbsolutePathBuf::current_dir().expect("current dir").into(),
            process_id: None,
            plugin_id: None,
            script_path: None,
            source: CommandExecutionSource::Agent,
            user_shell_response_handling: None,
            status: CommandExecutionStatus::InProgress,
            command_actions: Vec::new(),
            aggregated_output: None,
            exit_code: None,
            duration_ms: None,
        }
    }

    #[test]
    fn remove_resolved_prompt_removes_matching_user_input_only() {
        let mut manager = InterruptManager::new();
        manager.push_user_input(user_input("call-a"));
        manager.push_user_input(user_input("call-b"));
        assert!(manager.has_pending_prompt());

        assert!(
            manager.remove_resolved_prompt(&ResolvedAppServerRequest::UserInput {
                request_id: AppServerRequestId::String("call-b".to_string()),
            })
        );

        assert_eq!(manager.queue.len(), 1);
        assert!(manager.has_pending_prompt());
        let Some(QueuedInterrupt::RequestUserInput(remaining)) = manager.queue.front() else {
            panic!("expected remaining queued user input");
        };
        assert_eq!(
            remaining.request_id,
            AppServerRequestId::String("call-a".into())
        );
        assert!(
            manager.remove_resolved_prompt(&ResolvedAppServerRequest::UserInput {
                request_id: AppServerRequestId::String("call-a".to_string()),
            })
        );
        assert!(!manager.has_pending_prompt());
    }

    #[test]
    fn remove_resolved_prompt_matches_exec_approval_id() {
        let mut manager = InterruptManager::new();
        manager.push_exec_approval(exec_approval("call", Some("approval")));

        assert!(
            !manager.remove_resolved_prompt(&ResolvedAppServerRequest::ExecApproval {
                thread_id: "thread-1".to_string(),
                id: "call".to_string(),
            })
        );
        assert_eq!(manager.queue.len(), 1);

        assert!(
            manager.remove_resolved_prompt(&ResolvedAppServerRequest::ExecApproval {
                thread_id: "thread-1".to_string(),
                id: "approval".to_string(),
            })
        );
        assert!(manager.queue.is_empty());
    }

    #[test]
    fn remove_resolved_prompt_keeps_lifecycle_events() {
        let mut manager = InterruptManager::new();
        manager.push_item_started(command_execution("call"));
        assert!(!manager.has_pending_prompt());

        assert!(
            !manager.remove_resolved_prompt(&ResolvedAppServerRequest::ExecApproval {
                thread_id: "thread-1".to_string(),
                id: "call".to_string(),
            })
        );

        assert_eq!(manager.queue.len(), 1);
        assert!(matches!(
            manager.queue.front(),
            Some(QueuedInterrupt::ItemStarted(_))
        ));
    }
}

use crate::agent::api::AgentControl;
use crate::agent_communication::PENDING_MAILBOX_MESSAGES;
use crate::state::ActiveTurn;
use crate::state::MailboxDeliveryPhase;
use crate::state::TurnState;
use codex_diagnostics::GaugeGuard;
use codex_history::ResponseItemEnvelope;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AgentInputPresentation;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::is_sub_agent_completion_context_response_item_id;
use codex_protocol::turn_input::TurnStartOptions;
use codex_user_input::ResolvedUserInput;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

/// Host capture metadata belonging to one input, including steers within another turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputMetadata {
    /// Never restore a trusted live attachment from a persisted queue or caller metadata.
    #[serde(skip)]
    pub native_realtime_origin: codex_extension_api::NativeRealtimeOrigin,
    /// Private extension data carried with this queued input through completion.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extension_data: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_order: Option<u64>,
    /// Optional host-assigned UUID for this particular Responses user item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_item_uuid: Option<uuid::Uuid>,
    /// Core-assigned handoff identity carried through the input queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime_handoff_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_dictation: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "codex_history::UserInputOrigin::is_user"
    )]
    pub origin: codex_history::UserInputOrigin,
}

/// Input consumed by a regular turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TurnInput {
    UserInput {
        content: Vec<ResolvedUserInput>,
        client_id: Option<String>,
        #[serde(flatten)]
        metadata: UserInputMetadata,
    },
    AgentInput {
        content: Vec<ResolvedUserInput>,
        presentation: AgentInputPresentation,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        context: Vec<ResponseItem>,
        #[serde(flatten)]
        metadata: UserInputMetadata,
    },
    PreparedAgentInput {
        input: Box<codex_protocol::PreparedAgentInput>,
        #[serde(flatten)]
        metadata: UserInputMetadata,
    },
    FunctionCallOutput(#[serde(with = "turn_input_response_item")] ResponseItemEnvelope),
    // Preserve the existing serialized format while carrying injection API metadata
    // through the in-memory queue.
    ResponseItem(#[serde(with = "turn_input_response_item")] ResponseItemEnvelope),
    /// Local continuation signal for a shell result already canonically published and installed.
    /// It carries no content or authority and must never be submitted through serialized input.
    #[serde(skip)]
    UserShellContextReady,
    InterAgentCommunication(crate::PendingAgentMessage),
}

/// Client context attached to one submitted input.
#[derive(Debug, PartialEq)]
pub(crate) struct SubmittedAdditionalContext(pub(crate) BTreeMap<String, AdditionalContextEntry>);

/// An existing input and the optional client context submitted with it.
#[derive(Debug, PartialEq)]
pub(crate) struct InputQueueEntry {
    pub(crate) input: TurnInput,
    pub(crate) additional_context: Option<SubmittedAdditionalContext>,
}

impl InputQueueEntry {
    pub(crate) fn input_and_context(&self) -> (&TurnInput, Option<&SubmittedAdditionalContext>) {
        (&self.input, self.additional_context.as_ref())
    }
}

impl From<TurnInput> for InputQueueEntry {
    fn from(input: TurnInput) -> Self {
        Self {
            input,
            additional_context: None,
        }
    }
}

mod turn_input_response_item {
    use super::ResponseItem;
    use super::ResponseItemEnvelope;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serialize;
    use serde::Serializer;
    use serde::ser::Error as _;

    pub(super) fn serialize<S>(
        item: &ResponseItemEnvelope,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if item.metadata.is_some() {
            return Err(S::Error::custom(
                "annotated response items cannot cross the turn-input serialization boundary",
            ));
        }
        item.item.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<ResponseItemEnvelope, D::Error>
    where
        D: Deserializer<'de>,
    {
        ResponseItem::deserialize(deserializer).map(ResponseItemEnvelope::new)
    }
}

impl TurnInput {
    pub(crate) fn triggers_turn(&self) -> bool {
        match self {
            Self::InterAgentCommunication(mail) => mail.trigger_turn,
            Self::ResponseItem(_) => {
                !self.is_queue_only_mail() && !super::mcp_prompt::is_mcp_use_input(self)
            }
            Self::UserInput { .. }
            | Self::AgentInput { .. }
            | Self::PreparedAgentInput { .. }
            | Self::UserShellContextReady
            | Self::FunctionCallOutput(_) => true,
        }
    }

    pub(crate) fn is_prompt(&self) -> bool {
        matches!(
            self,
            Self::UserInput { .. } | Self::AgentInput { .. } | Self::PreparedAgentInput { .. }
        )
    }
}

#[derive(Clone)]
pub(crate) enum PromptInputKind {
    User {
        client_id: Option<String>,
        metadata: UserInputMetadata,
    },
    Agent {
        presentation: AgentInputPresentation,
        metadata: UserInputMetadata,
    },
}

/// Steering takes precedence when several kinds of input are pending together.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum InputQueueActivity {
    Mailbox,
    Steer,
}

impl TurnInput {
    fn is_queue_only_mail(&self) -> bool {
        match self {
            Self::InterAgentCommunication(communication) => !communication.trigger_turn,
            Self::ResponseItem(ResponseItemEnvelope {
                item: ResponseItem::AgentMessage { .. },
                ..
            }) => true,
            Self::UserInput { .. }
            | Self::AgentInput { .. }
            | Self::PreparedAgentInput { .. }
            | Self::UserShellContextReady
            | Self::FunctionCallOutput(_)
            | Self::ResponseItem(_) => false,
        }
    }

    fn wait_activity(&self) -> InputQueueActivity {
        match self {
            Self::InterAgentCommunication(_)
            | Self::ResponseItem(ResponseItemEnvelope {
                item: ResponseItem::AgentMessage { .. },
                ..
            }) => InputQueueActivity::Mailbox,
            Self::UserInput { .. }
            | Self::AgentInput { .. }
            | Self::PreparedAgentInput { .. }
            | Self::UserShellContextReady
            | Self::FunctionCallOutput(_)
            | Self::ResponseItem(_) => InputQueueActivity::Steer,
        }
    }
}

pub(super) enum CompletionCommunicationCommit {
    Ordinary,
    Started(ResponseItemId),
    AlreadyStarted,
}

pub(super) struct ShutdownCompletionCommunications {
    pub(super) communications: Vec<crate::PendingAgentMessage>,
    pub(super) has_committing: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompletionMailPhase {
    Leased,
    Committing,
}

struct InFlightCompletionMail {
    mail: PendingMailboxCommunication,
    sequence: u64,
    phase: CompletionMailPhase,
}

#[derive(Default)]
struct MailboxState {
    pending_mails: VecDeque<PendingMailboxCommunication>,
    in_flight_completion_mails: HashMap<ResponseItemId, InFlightCompletionMail>,
    next_sequence: u64,
}

/// Turn-local pending input storage owned by the input queue flow.
#[derive(Default)]
pub(crate) struct TurnInputQueue {
    items: Vec<InputQueueEntry>,
    /// End positions of notifying writes of each kind, relative to `items`.
    /// Passive context must not keep a consumed notification active.
    notified_steer_end: usize,
    notified_mailbox_end: usize,
}

/// Session-scoped pending input storage and active-turn mailbox delivery coordination.
pub(crate) struct InputQueue {
    pub(super) completion_commit_changed: tokio::sync::Notify,
    activity_tx: watch::Sender<InputQueueActivity>,
    controller: Option<(ThreadId, Arc<dyn AgentControl>, watch::Receiver<bool>)>,
    steer_activity_tx: watch::Sender<u64>,
    mailbox: Mutex<MailboxState>,
    pub(super) pending_work_wake: Notify,
    idle_pending_input: Mutex<QueuedTurnInput>,
}

#[derive(Default)]
struct QueuedTurnInput {
    items: Vec<InputQueueEntry>,
    deferred: Vec<InputQueueEntry>,
    start_options: TurnStartOptions,
}

pub(crate) struct PendingMailboxCommunication {
    pub(crate) communication: crate::PendingAgentMessage,
    start_options: TurnStartOptions,
    injected_after: Vec<ResponseItemEnvelope>,
    _diagnostics_guard: GaugeGuard,
}

impl PendingMailboxCommunication {
    fn new(communication: crate::PendingAgentMessage, start_options: TurnStartOptions) -> Self {
        Self {
            communication,
            start_options,
            injected_after: Vec::new(),
            _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
        }
    }
}

impl Clone for PendingMailboxCommunication {
    fn clone(&self) -> Self {
        Self {
            communication: self.communication.clone(),
            start_options: self.start_options.clone(),
            injected_after: self.injected_after.clone(),
            _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
        }
    }
}

impl InputQueue {
    pub(crate) fn new() -> Self {
        let (activity_tx, _) = watch::channel(InputQueueActivity::Mailbox);
        let (steer_activity_tx, _) = watch::channel(/*init*/ 0);
        Self {
            completion_commit_changed: tokio::sync::Notify::new(),
            activity_tx,
            controller: None,
            steer_activity_tx,
            mailbox: Mutex::new(MailboxState::default()),
            pending_work_wake: Notify::new(),
            idle_pending_input: Mutex::new(QueuedTurnInput::default()),
        }
    }

    pub(crate) fn with_controller(thread_id: ThreadId, control: Arc<dyn AgentControl>) -> Self {
        let updates = control.watch_mailbox(thread_id);
        Self {
            controller: Some((thread_id, control, updates)),
            ..Self::new()
        }
    }

    pub(crate) fn mailbox_updates(&self) -> Option<watch::Receiver<bool>> {
        self.controller
            .as_ref()
            .map(|(_, _, updates)| updates.clone())
    }

    pub(crate) fn notify_mailbox(&self) {
        self.activity_tx.send_replace(InputQueueActivity::Mailbox);
    }

    fn read_mailbox(&self, pending: &mut VecDeque<PendingMailboxCommunication>) {
        if let Some((thread_id, control, _)) = &self.controller {
            pending.extend(
                control
                    .take_mailbox(*thread_id)
                    .into_iter()
                    .map(|communication| {
                        PendingMailboxCommunication::new(communication, TurnStartOptions::default())
                    }),
            );
        }
    }

    pub(crate) async fn subscribe_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
    ) -> (
        watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let activity_rx = self.activity_tx.subscribe();
        let turn_activity = if let Some(turn_state) = turn_state {
            turn_state.lock().await.pending_input.pending_activity()
        } else {
            None
        };
        let pending_activity = if let Some(activity) = turn_activity {
            Some(activity)
        } else if self.has_pending_mailbox_items().await {
            Some(InputQueueActivity::Mailbox)
        } else {
            None
        };
        (activity_rx, pending_activity)
    }

    /// Subscribe to user/agent prompt input without observing mailbox-only activity.
    ///
    /// The activity receiver is created before checking pending turn input so input
    /// added during the check is either observed as pending or as a generation change.
    pub(crate) async fn subscribe_steer_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
    ) -> (watch::Receiver<u64>, bool) {
        let activity_rx = self.steer_activity_tx.subscribe();
        let has_pending_steer = if let Some(turn_state) = turn_state {
            turn_state
                .lock()
                .await
                .pending_input
                .as_slice()
                .iter()
                .any(|entry| entry.input.is_prompt())
        } else {
            false
        };
        (activity_rx, has_pending_steer)
    }

    pub(crate) async fn enqueue_mailbox_communication(
        &self,
        communication: crate::PendingAgentMessage,
        start_options: TurnStartOptions,
    ) {
        let mut mailbox = self.mailbox.lock().await;
        // Retained controller mail precedes newly accepted mail after reload.
        self.read_mailbox(&mut mailbox.pending_mails);
        mailbox
            .pending_mails
            .push_back(PendingMailboxCommunication {
                communication,
                start_options,
                injected_after: Vec::new(),
                _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
            });
        self.activity_tx.send_replace(InputQueueActivity::Mailbox);
    }

    /// Turn-local input drains before the mailbox. Keep queue-only mail behind a
    /// pending task, even if that task has to wait for the next turn.
    pub(super) async fn try_enqueue_after_followup(
        &self,
        items: &mut Vec<ResponseItemEnvelope>,
    ) -> bool {
        let mut mailbox = self.mailbox.lock().await;
        let pending = &mut mailbox.pending_mails;
        if pending.iter().any(|mail| mail.communication.trigger_turn)
            && items.iter().all(|item| item.metadata.is_none())
            && super::inject::plaintext_agent_messages(items.iter().map(|item| &item.item))
                .is_some()
            && let Some(tail) = pending.back_mut()
        {
            // Keep these as injected items so interruption and shutdown can save them.
            tail.injected_after.append(items);
            self.notify_mailbox();
            return true;
        }
        false
    }

    pub(super) async fn take_injected_mail(&self) -> Vec<ResponseItemEnvelope> {
        self.mailbox
            .lock()
            .await
            .pending_mails
            .iter_mut()
            .flat_map(|mail| std::mem::take(&mut mail.injected_after))
            .collect()
    }

    pub(crate) async fn has_pending_mailbox_items(&self) -> bool {
        !self.mailbox.lock().await.pending_mails.is_empty()
            || self
                .controller
                .as_ref()
                .is_some_and(|(_, _, updates)| *updates.borrow())
    }

    /// Native and injected mail qualify only while the matching turn still accepts mail.
    pub(crate) async fn should_preempt_sampling_for_mail(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> bool {
        let native_mail_pending = self.has_pending_mailbox_items().await;
        let Some(turn_state) = self.turn_state_for_sub_id(active_turn, sub_id).await else {
            return false;
        };
        let turn_state = turn_state.lock().await;
        turn_state.accepts_mailbox_delivery_for_current_turn()
            && (native_mail_pending
                || turn_state.pending_input.items.iter().any(|entry| {
                    matches!(
                        &entry.input,
                        TurnInput::ResponseItem(ResponseItemEnvelope {
                            item: ResponseItem::AgentMessage { .. },
                            ..
                        })
                    )
                }))
    }

    pub(crate) async fn pending_mailbox_response_item_ids(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
    ) -> Vec<ResponseItemId> {
        let mut response_item_ids = if let Some(turn_state) = turn_state {
            turn_state
                .lock()
                .await
                .pending_input
                .as_slice()
                .iter()
                .filter_map(|input| match &input.input {
                    TurnInput::InterAgentCommunication(communication) => communication.id.clone(),
                    TurnInput::UserInput { .. }
                    | TurnInput::FunctionCallOutput(_)
                    | TurnInput::AgentInput { .. }
                    | TurnInput::PreparedAgentInput { .. }
                    | TurnInput::UserShellContextReady
                    | TurnInput::ResponseItem(_) => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        response_item_ids.extend(
            mailbox
                .pending_mails
                .iter()
                .filter_map(|mail| mail.communication.id.clone()),
        );
        response_item_ids
    }

    pub(crate) async fn queued_turn_inputs(&self) -> Vec<TurnInput> {
        let queued = self.idle_pending_input.lock().await;
        queued
            .items
            .iter()
            .chain(&queued.deferred)
            .map(|entry| entry.input.clone())
            .collect()
    }

    pub(crate) async fn queue_turn_inputs(&self, input: Vec<impl Into<InputQueueEntry>>) {
        self.idle_pending_input
            .lock()
            .await
            .items
            .extend(input.into_iter().map(Into::into));
    }

    pub(crate) async fn take_queued_turn_inputs(&self) -> Vec<InputQueueEntry> {
        self.take_queued_items_for_next_turn().await.0
    }

    pub(crate) async fn queue_turn_inputs_for_next_turn(
        &self,
        input: Vec<impl Into<InputQueueEntry>>,
        start_options: TurnStartOptions,
    ) {
        let mut queued = self.idle_pending_input.lock().await;
        if !input.is_empty() && queued.deferred.is_empty() {
            queued.start_options = start_options;
        }
        queued.deferred.extend(input.into_iter().map(Into::into));
    }

    pub(crate) async fn take_queued_items_for_next_turn(
        &self,
    ) -> (Vec<InputQueueEntry>, TurnStartOptions) {
        let mut queued = std::mem::take(&mut *self.idle_pending_input.lock().await);
        queued.items.extend(queued.deferred);
        (queued.items, queued.start_options)
    }

    pub(crate) async fn deferred_wake_options(&self) -> Option<TurnStartOptions> {
        let queued = self.idle_pending_input.lock().await;
        (queued.start_options != TurnStartOptions::default()).then(|| queued.start_options.clone())
    }

    pub(crate) async fn has_queued_turn_trigger(&self) -> bool {
        self.has_queued_turn_trigger_at_boundary(/*between_turns*/ true)
            .await
    }

    async fn has_queued_turn_trigger_at_boundary(&self, between_turns: bool) -> bool {
        let queued = self.idle_pending_input.lock().await;
        queued
            .items
            .iter()
            .chain(queued.deferred.iter().filter(|_| between_turns))
            .map(|entry| &entry.input)
            .any(TurnInput::triggers_turn)
    }

    pub(crate) async fn has_trigger_turn_mailbox_items(&self) -> bool {
        self.has_mailbox_items_matching(|mail| mail.trigger_turn)
            .await
    }

    pub(crate) async fn has_mailbox_items_matching(
        &self,
        predicate: impl Fn(&crate::PendingAgentMessage) -> bool,
    ) -> bool {
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        mailbox
            .pending_mails
            .iter()
            .any(|mail| predicate(&mail.communication))
    }

    pub(crate) async fn drain_mailbox(&self) -> Vec<PendingMailboxCommunication> {
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        mailbox.pending_mails.drain(..).collect()
    }

    /// Keep terminal results and tracked parent reports for the closing writer.
    /// Leave other mail in delivery order for a later reload.
    pub(super) async fn drain_shutdown_results(&self) -> Vec<crate::PendingAgentMessage> {
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        let pending = &mut mailbox.pending_mails;
        let mut results = Vec::new();
        for _ in 0..pending.len() {
            let Some(mail) = pending.pop_front() else {
                break;
            };
            if mail.communication.is_terminal_result() || mail.communication.awaits_result_write() {
                results.push(mail.communication);
            } else {
                pending.push_back(mail);
            }
        }
        results
    }

    pub(crate) async fn pending_wake_options(&self) -> Option<TurnStartOptions> {
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        let mails = &mailbox.pending_mails;
        let mut options = Self::trigger_turn_options(mails)?;
        if let Some(mail) = mails.iter().find(|mail| mail.communication.trigger_turn) {
            options.initiating_agent_path = Some(mail.communication.author.clone());
        }
        Some(options)
    }

    fn trigger_turn_options(
        pending_mails: &VecDeque<PendingMailboxCommunication>,
    ) -> Option<TurnStartOptions> {
        // A later follow-up supersedes the earlier choice, including an omitted choice.
        let mut start_options = pending_mails
            .iter()
            .rev()
            .find(|mail| mail.communication.trigger_turn)
            .map(|mail| mail.start_options.clone())?;
        start_options.parent_turn_id = pending_mails
            .iter()
            .filter(|mail| mail.communication.trigger_turn)
            .map(|mail| mail.start_options.parent_turn_id.as_deref())
            .reduce(|expected, candidate| expected.filter(|id| candidate == Some(*id)))
            .and_then(|id| id.filter(|id| !id.trim().is_empty()).map(str::to_string));
        start_options.root_turn_id = pending_mails
            .iter()
            .find(|mail| mail.communication.trigger_turn)
            .and_then(|mail| {
                mail.start_options
                    .parent_turn_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                    .and(mail.start_options.root_turn_id.as_deref())
                    .filter(|id| !id.trim().is_empty())
            })
            .map(str::to_string);
        Some(start_options)
    }

    pub(crate) async fn drain_mailbox_input_items(&self) -> (Vec<TurnInput>, TurnStartOptions) {
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        let start_options = Self::trigger_turn_options(&mailbox.pending_mails).unwrap_or_default();
        let mut pending_mails = std::mem::take(&mut mailbox.pending_mails);
        Self::lease_completion_communications(&mut mailbox, pending_mails.make_contiguous());
        let items = pending_mails
            .drain(..)
            .flat_map(|mail| {
                std::iter::once(TurnInput::InterAgentCommunication(mail.communication))
                    .chain(mail.injected_after.into_iter().map(TurnInput::ResponseItem))
            })
            .collect();
        (items, start_options)
    }

    pub(super) async fn drain_completion_communications_for_shutdown(
        &self,
    ) -> ShutdownCompletionCommunications {
        let mut completion_mails = {
            let mut queued_input = self.idle_pending_input.lock().await;
            let mut completion_mails = Vec::new();
            let mut retained_input = Vec::new();
            let deferred = std::mem::take(&mut queued_input.deferred);
            queued_input.items.extend(deferred);
            for input in std::mem::take(&mut queued_input.items) {
                match input.input {
                    TurnInput::InterAgentCommunication(communication)
                        if completion_context_response_item_id(&communication).is_some() =>
                    {
                        completion_mails.push(PendingMailboxCommunication {
                            communication,
                            start_options: TurnStartOptions::default(),
                            injected_after: Vec::new(),
                            _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
                        });
                    }
                    retained => retained_input.push(InputQueueEntry {
                        input: retained,
                        ..input
                    }),
                }
            }
            queued_input.items = retained_input;
            if queued_input.items.is_empty() {
                queued_input.start_options = TurnStartOptions::default();
            }
            completion_mails
        };
        let mut mailbox = self.mailbox.lock().await;
        Self::restore_completion_communications(&mut mailbox, Vec::new());
        self.read_mailbox(&mut mailbox.pending_mails);
        let (mailbox_completions, ordinary_mails): (Vec<_>, Vec<_>) = mailbox
            .pending_mails
            .drain(..)
            .partition(|mail| completion_context_response_item_id(&mail.communication).is_some());
        mailbox.pending_mails.extend(ordinary_mails);
        completion_mails.extend(mailbox_completions);
        let mut response_item_ids = HashSet::new();
        completion_mails.retain(|mail| {
            completion_context_response_item_id(&mail.communication)
                .is_some_and(|response_item_id| response_item_ids.insert(response_item_id))
        });
        Self::lease_completion_communications(&mut mailbox, &completion_mails);
        let has_committing = mailbox
            .in_flight_completion_mails
            .values()
            .any(|in_flight| in_flight.phase == CompletionMailPhase::Committing);
        ShutdownCompletionCommunications {
            communications: completion_mails
                .into_iter()
                .map(|mail| mail.communication)
                .collect(),
            has_committing,
        }
    }

    fn lease_completion_communications(
        mailbox: &mut MailboxState,
        mails: &[PendingMailboxCommunication],
    ) {
        for mail in mails {
            let Some(response_item_id) = completion_context_response_item_id(&mail.communication)
            else {
                continue;
            };
            if mailbox
                .in_flight_completion_mails
                .contains_key(&response_item_id)
            {
                continue;
            }
            let sequence = mailbox.next_sequence;
            mailbox.next_sequence = mailbox.next_sequence.wrapping_add(1);
            mailbox.in_flight_completion_mails.insert(
                response_item_id,
                InFlightCompletionMail {
                    mail: mail.clone(),
                    sequence,
                    phase: CompletionMailPhase::Leased,
                },
            );
        }
    }

    pub(super) async fn begin_completion_communication_commit(
        &self,
        communication: &InterAgentCommunication,
    ) -> CompletionCommunicationCommit {
        let Some(response_item_id) = completion_context_response_item_id(communication) else {
            return CompletionCommunicationCommit::Ordinary;
        };
        let mut mailbox = self.mailbox.lock().await;
        self.read_mailbox(&mut mailbox.pending_mails);
        if mailbox.pending_mails.iter().any(|pending| {
            completion_context_response_item_id(&pending.communication).as_ref()
                == Some(&response_item_id)
        }) {
            return CompletionCommunicationCommit::AlreadyStarted;
        }
        if let Some(in_flight) = mailbox
            .in_flight_completion_mails
            .get_mut(&response_item_id)
        {
            if in_flight.phase == CompletionMailPhase::Committing {
                return CompletionCommunicationCommit::AlreadyStarted;
            }
            in_flight.phase = CompletionMailPhase::Committing;
        } else {
            let sequence = mailbox.next_sequence;
            mailbox.next_sequence = mailbox.next_sequence.wrapping_add(1);
            mailbox.in_flight_completion_mails.insert(
                response_item_id.clone(),
                InFlightCompletionMail {
                    mail: PendingMailboxCommunication {
                        communication: communication.clone().into(),
                        start_options: TurnStartOptions::default(),
                        injected_after: Vec::new(),
                        _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
                    },
                    sequence,
                    phase: CompletionMailPhase::Committing,
                },
            );
        }
        CompletionCommunicationCommit::Started(response_item_id)
    }

    pub(super) async fn acknowledge_completion_communication(
        &self,
        response_item_id: &ResponseItemId,
    ) {
        self.mailbox
            .lock()
            .await
            .in_flight_completion_mails
            .remove(response_item_id);
        self.completion_commit_changed.notify_waiters();
    }

    fn restore_completion_communications(
        mailbox: &mut MailboxState,
        staged: Vec<crate::PendingAgentMessage>,
    ) -> bool {
        let mut restored = mailbox
            .in_flight_completion_mails
            .iter()
            .filter_map(|(response_item_id, in_flight)| {
                (in_flight.phase == CompletionMailPhase::Leased).then_some((
                    response_item_id.clone(),
                    in_flight.sequence,
                    in_flight.mail.clone(),
                ))
            })
            .collect::<Vec<_>>();
        let mut restored_ids = restored
            .iter()
            .map(|(response_item_id, _, _)| response_item_id.clone())
            .collect::<HashSet<_>>();
        for communication in staged {
            let Some(response_item_id) = completion_context_response_item_id(&communication) else {
                continue;
            };
            if restored_ids.contains(&response_item_id)
                || mailbox
                    .in_flight_completion_mails
                    .get(&response_item_id)
                    .is_some_and(|in_flight| in_flight.phase == CompletionMailPhase::Committing)
            {
                continue;
            }
            let sequence = mailbox.next_sequence;
            mailbox.next_sequence = mailbox.next_sequence.wrapping_add(1);
            restored_ids.insert(response_item_id.clone());
            restored.push((
                response_item_id,
                sequence,
                PendingMailboxCommunication {
                    communication,
                    start_options: TurnStartOptions::default(),
                    injected_after: Vec::new(),
                    _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
                },
            ));
        }
        if restored.is_empty() {
            return false;
        }
        restored.sort_by_key(|(_, sequence, _)| *sequence);
        for (response_item_id, _, _) in &restored {
            mailbox.in_flight_completion_mails.remove(response_item_id);
        }
        let mut pending_ids = mailbox
            .pending_mails
            .iter()
            .filter_map(|mail| completion_context_response_item_id(&mail.communication))
            .collect::<HashSet<_>>();
        let mut restored_any = false;
        for (response_item_id, _, mail) in restored.into_iter().rev() {
            if pending_ids.insert(response_item_id) {
                mailbox.pending_mails.push_front(mail);
                restored_any = true;
            }
        }
        restored_any
    }

    pub(crate) async fn turn_state_for_sub_id(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> Option<Arc<Mutex<TurnState>>> {
        let active = active_turn.lock().await;
        active.as_ref().and_then(|active_turn| {
            active_turn
                .task
                .as_ref()
                .is_some_and(|task| task.turn_context.sub_id == sub_id)
                .then(|| Arc::clone(&active_turn.turn_state))
        })
    }

    pub(crate) async fn has_pending_user_input(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> bool {
        let Some(state) = self.turn_state_for_sub_id(active_turn, sub_id).await else {
            return false;
        };
        state.lock().await.pending_input.has_user_input()
    }

    /// Signal once a user message is queued for this sampling request.
    pub(crate) async fn watch_user_input(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
        interrupt: CancellationToken,
    ) -> Option<AbortOnDropHandle<()>> {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await?;
        // Subscribe before inspecting the queue so an arrival cannot be missed.
        let mut activity = self.activity_tx.subscribe();
        Some(AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                if turn_state.lock().await.pending_input.has_user_input() {
                    interrupt.cancel();
                    return;
                }
                if activity.changed().await.is_err() {
                    return;
                }
            }
        })))
    }

    /// Clear any pending waiters and input buffered for the current turn.
    pub(crate) async fn clear_pending(&self, active_turn: &ActiveTurn) {
        // Pending mail can own extension attachments whose destructors need the lock released.
        let pending_input = {
            let mut turn_state = active_turn.turn_state.lock().await;
            active_turn.prompts.clear();
            turn_state.clear_pending_waiters();
            std::mem::take(&mut turn_state.pending_input)
        };
        // Completion leases, terminal sends and verified singleton context survive interruption.
        let mut completion_communications = Vec::new();
        let mut other_results = Vec::new();
        let mut persistent_context = Vec::new();
        for entry in pending_input.items {
            match entry.input {
                TurnInput::InterAgentCommunication(message) => {
                    if completion_context_response_item_id(&message).is_some() {
                        completion_communications.push(message);
                    } else if message.awaits_result_write() {
                        other_results.extend(message.into_unread_result());
                    } else if message.is_terminal_result() {
                        other_results.push(message);
                    }
                }
                TurnInput::ResponseItem(ref envelope)
                    if codex_history::persistent_agent_reply_route_source(envelope).is_some() =>
                {
                    persistent_context.push(entry);
                }
                TurnInput::UserInput { .. }
                | TurnInput::FunctionCallOutput(_)
                | TurnInput::AgentInput { .. }
                | TurnInput::PreparedAgentInput { .. }
                | TurnInput::ResponseItem(_)
                | TurnInput::UserShellContextReady => {}
            }
        }
        if !persistent_context.is_empty() {
            self.queue_turn_inputs_for_next_turn(persistent_context, TurnStartOptions::default())
                .await;
        }
        let mut mailbox = self.mailbox.lock().await;
        let restored_results = !other_results.is_empty();
        for communication in other_results.into_iter().rev() {
            mailbox
                .pending_mails
                .push_front(PendingMailboxCommunication::new(
                    communication,
                    TurnStartOptions::default(),
                ));
        }
        if Self::restore_completion_communications(&mut mailbox, completion_communications)
            || restored_results
        {
            self.notify_mailbox();
        }
    }

    pub(crate) async fn defer_mailbox_delivery_to_next_turn(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await;
        let Some(turn_state) = turn_state else {
            return;
        };
        let mut turn_state = turn_state.lock().await;
        // Explicit same-turn work still needs a follow-up. Queue-only agent mail does not: keep
        // it pending so task completion records it for the next turn without sampling again.
        if turn_state
            .pending_input
            .items
            .iter()
            .any(|entry| !entry.input.is_queue_only_mail())
        {
            return;
        }
        turn_state.set_mailbox_delivery_phase(MailboxDeliveryPhase::NextTurn);
    }

    pub(crate) async fn accept_mailbox_delivery_for_current_turn(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await;
        let Some(turn_state) = turn_state else {
            return;
        };
        self.accept_mailbox_delivery_for_turn_state(turn_state.as_ref())
            .await;
    }

    pub(super) async fn accept_mailbox_delivery_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
    ) {
        turn_state
            .lock()
            .await
            .accept_mailbox_delivery_for_current_turn();
    }

    pub(super) async fn extend_pending_input_and_notify_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: Vec<impl Into<InputQueueEntry>>,
    ) {
        let input: Vec<InputQueueEntry> = input.into_iter().map(Into::into).collect();
        let activity = input.iter().map(|entry| entry.input.wait_activity()).max();
        let queue_only_mail =
            !input.is_empty() && input.iter().all(|entry| entry.input.is_queue_only_mail());
        let has_prompt_input = input.iter().any(|entry| entry.input.is_prompt());
        {
            let mut turn_state = turn_state.lock().await;
            let previous_len = turn_state.pending_input.items.len();
            for (index, entry) in input.iter().enumerate() {
                let end = previous_len + index + 1;
                match entry.input.wait_activity() {
                    InputQueueActivity::Steer => turn_state.pending_input.notified_steer_end = end,
                    InputQueueActivity::Mailbox => {
                        turn_state.pending_input.notified_mailbox_end = end;
                    }
                }
            }
            turn_state.pending_input.items.extend(input);
            if !queue_only_mail {
                turn_state.accept_mailbox_delivery_for_current_turn();
            }
        }
        if has_prompt_input {
            self.steer_activity_tx
                .send_modify(|generation| *generation = (*generation).saturating_add(1));
        }
        self.activity_tx
            .send_replace(activity.unwrap_or(InputQueueActivity::Steer));
    }

    pub(crate) async fn extend_pending_input_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: Vec<impl Into<InputQueueEntry>>,
    ) {
        let input = input.into_iter().map(Into::into);
        turn_state.lock().await.pending_input.items.extend(input);
    }

    pub(crate) async fn take_pending_input_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
    ) -> Vec<InputQueueEntry> {
        std::mem::take(&mut turn_state.lock().await.pending_input).items
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn get_pending_input(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
    ) -> (Vec<InputQueueEntry>, TurnStartOptions) {
        let (pending_input, accepts_mailbox_delivery, mcp_boundary, between_turns) = {
            let mut active = active_turn.lock().await;
            match active.as_mut() {
                Some(active_turn) => {
                    let mut turn_state = active_turn.turn_state.lock().await;
                    let accepts_mailbox_delivery =
                        turn_state.accepts_mailbox_delivery_for_current_turn();
                    let boundary = turn_state
                        .pending_input
                        .items
                        .iter()
                        .position(|entry| super::mcp_prompt::is_mcp_use_input(&entry.input));
                    let pending_input = if accepts_mailbox_delivery {
                        if let Some(end) = boundary {
                            let pending_input = &mut turn_state.pending_input;
                            pending_input.notified_steer_end =
                                pending_input.notified_steer_end.saturating_sub(end);
                            pending_input.notified_mailbox_end =
                                pending_input.notified_mailbox_end.saturating_sub(end);
                            turn_state.pending_input.items.drain(..end).collect()
                        } else {
                            std::mem::take(&mut turn_state.pending_input).items
                        }
                    } else {
                        Vec::new()
                    };
                    (
                        pending_input,
                        accepts_mailbox_delivery,
                        boundary.is_some(),
                        active_turn.task.is_none() && active_turn.finishing.is_none(),
                    )
                }
                None => (Vec::new(), true, false, true),
            }
        };
        if !accepts_mailbox_delivery || mcp_boundary {
            return (pending_input, TurnStartOptions::default());
        }
        let (mut queued, queued_options) = if between_turns {
            self.take_queued_items_for_next_turn().await
        } else {
            (
                std::mem::take(&mut self.idle_pending_input.lock().await.items),
                TurnStartOptions::default(),
            )
        };
        queued.extend(pending_input);
        let pending_input = queued;
        let (mailbox_items, mailbox_options) = self.drain_mailbox_input_items().await;
        let start_options = if queued_options != TurnStartOptions::default() {
            queued_options
        } else {
            mailbox_options
        };
        let mut pending_input = pending_input;
        pending_input.extend(mailbox_items.into_iter().map(InputQueueEntry::from));
        (pending_input, start_options)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state reads must remain atomic"
    )]
    pub(crate) async fn has_pending_input(&self, active_turn: &Mutex<Option<ActiveTurn>>) -> bool {
        let (has_turn_pending_input, accepts_mailbox_delivery, mcp_boundary, between_turns) = {
            let active = active_turn.lock().await;
            match active.as_ref() {
                Some(active_turn) => {
                    let turn_state = active_turn.turn_state.lock().await;
                    let boundary = turn_state
                        .pending_input
                        .items
                        .iter()
                        .position(|entry| super::mcp_prompt::is_mcp_use_input(&entry.input));
                    (
                        boundary.unwrap_or(turn_state.pending_input.items.len()) > 0,
                        turn_state.accepts_mailbox_delivery_for_current_turn(),
                        boundary.is_some(),
                        active_turn.task.is_none() && active_turn.finishing.is_none(),
                    )
                }
                None => (false, true, false, true),
            }
        };
        if !accepts_mailbox_delivery {
            return false;
        }
        if has_turn_pending_input {
            return true;
        }
        if mcp_boundary {
            return false;
        }
        self.has_queued_turn_trigger_at_boundary(between_turns)
            .await
            || self.has_pending_mailbox_items().await
    }
}

fn completion_context_response_item_id(
    communication: &InterAgentCommunication,
) -> Option<ResponseItemId> {
    communication
        .id
        .as_ref()
        .filter(|id| is_sub_agent_completion_context_response_item_id(id.as_str()))
        .cloned()
}

impl TurnInputQueue {
    pub(crate) fn append_to_front(&mut self, mut items: Vec<InputQueueEntry>) {
        if self.notified_steer_end > 0 {
            self.notified_steer_end += items.len();
        }
        if self.notified_mailbox_end > 0 {
            self.notified_mailbox_end += items.len();
        }
        items.append(&mut self.items);
        self.items = items;
    }

    pub(crate) fn as_slice(&self) -> &[InputQueueEntry] {
        &self.items
    }

    pub(crate) fn take(&mut self) -> Vec<InputQueueEntry> {
        std::mem::take(self).items
    }

    pub(crate) fn has_user_input(&self) -> bool {
        self.items
            .iter()
            // Input behind an explicit-use boundary belongs to the next turn, not
            // the response watched by the current instant-interrupt observer.
            .take_while(|input| !super::is_mcp_use_input(&input.input))
            .any(|input| matches!(input.input, TurnInput::UserInput { .. }))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn pending_activity(&self) -> Option<InputQueueActivity> {
        let notified_activity = if self.notified_steer_end > 0 {
            Some(InputQueueActivity::Steer)
        } else if self.notified_mailbox_end > 0 {
            Some(InputQueueActivity::Mailbox)
        } else {
            None
        };
        self.items
            .iter()
            .filter(|entry| !matches!(entry.input, TurnInput::ResponseItem(_)))
            .map(|entry| entry.input.wait_activity())
            .chain(notified_activity)
            .max()
    }
}

#[cfg(test)]
#[path = "input_queue_mcp_tests.rs"]
mod mcp_boundary_tests;

#[cfg(test)]
#[path = "input_queue_shutdown_tests.rs"]
mod shutdown_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PendingAgentMessage;
    use crate::context::AgentContextIdentity;
    use crate::context::AgentReplyRoute;
    use crate::context::ContextualUserFragment;
    use codex_history::CodexHarnessMetadata;
    use codex_protocol::AgentPath;
    use codex_protocol::ThreadId;
    use codex_protocol::models::ContentItem;
    use codex_protocol::protocol::InterAgentCommunication;
    use codex_protocol::protocol::new_sub_agent_completion_context_response_item_id;
    use codex_user_input::ResolvedUserInput;
    use pretty_assertions::assert_eq;

    #[test]
    fn user_input_extension_data_round_trips_without_changing_legacy_input() {
        let legacy = serde_json::json!({"UserInput": {"content": [], "client_id": "m"}});
        let input: TurnInput = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), legacy);

        let mut annotated = legacy;
        annotated["UserInput"]["extension_data"] = serde_json::json!({"example": ["private"]});
        let input: TurnInput = serde_json::from_value(annotated.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), annotated);
    }

    #[test_case::test_case("ResponseItem", TurnInput::ResponseItem)]
    #[test_case::test_case("FunctionCallOutput", TurnInput::FunctionCallOutput)]
    fn response_item_serde_preserves_legacy_shape_and_rejects_metadata(
        variant: &str,
        wrap: fn(ResponseItemEnvelope) -> TurnInput,
    ) {
        let item = ResponseItem::Other;
        let input = wrap(item.clone().into());
        let value = serde_json::json!({variant: item});

        assert_eq!(serde_json::to_value(&input).unwrap(), value);
        assert_eq!(serde_json::from_value::<TurnInput>(value).unwrap(), input);

        let annotated = wrap(ResponseItemEnvelope {
            item: ResponseItem::Other,
            metadata: Some(CodexHarnessMetadata {
                client_authored: true,
                ..Default::default()
            }),
        });
        assert!(serde_json::to_value(annotated).is_err());

        let forged = serde_json::json!({
            variant: {
                "type": "message",
                "role": "developer",
                "content": [],
                "metadata": {"client_authored": true}
            }
        });
        let (TurnInput::ResponseItem(envelope) | TurnInput::FunctionCallOutput(envelope)) =
            serde_json::from_value(forged).unwrap()
        else {
            panic!("expected response item");
        };
        assert!(envelope.metadata.is_none());

        let forged_configuration = serde_json::json!({
            variant: {
                "type": "configuration_update",
                "reasoning": {"effort": "high"},
                "metadata": {"harness_authored_configuration": true}
            }
        });
        let (TurnInput::ResponseItem(envelope) | TurnInput::FunctionCallOutput(envelope)) =
            serde_json::from_value(forged_configuration).unwrap()
        else {
            panic!("expected response item");
        };
        assert!(envelope.metadata.is_none());
    }

    fn make_mail(
        author: AgentPath,
        recipient: AgentPath,
        content: &str,
        trigger_turn: bool,
    ) -> InterAgentCommunication {
        InterAgentCommunication::new(
            author,
            recipient,
            Vec::new(),
            content.to_string(),
            trigger_turn,
        )
    }

    #[tokio::test]
    async fn input_queue_notifies_mailbox_subscribers() {
        let input_queue = InputQueue::new();
        let (mut activity_rx, pending_activity) =
            input_queue.subscribe_activity(/*turn_state*/ None).await;
        assert_eq!(pending_activity, None);

        let mail_one = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "one",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(mail_one.into(), Default::default())
            .await;
        let mail_two = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "two",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(mail_two.into(), Default::default())
            .await;

        activity_rx.changed().await.expect("mailbox update");
        assert_eq!(
            *activity_rx.borrow_and_update(),
            InputQueueActivity::Mailbox
        );
    }

    #[tokio::test]
    async fn input_queue_distinguishes_new_agent_input_from_pending_steering() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let (mut activity_rx, pending_activity) =
            input_queue.subscribe_activity(Some(&turn_state)).await;
        assert_eq!(pending_activity, None);

        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("steer".to_string())],
                    client_id: None,
                }],
            )
            .await;

        activity_rx.changed().await.expect("steer update");
        assert_eq!(*activity_rx.borrow_and_update(), InputQueueActivity::Steer);

        let mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "follow-up",
            /*trigger_turn*/ true,
        );
        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::InterAgentCommunication(mail.into())],
            )
            .await;
        activity_rx.changed().await.expect("mailbox update");
        assert_eq!(
            *activity_rx.borrow_and_update(),
            InputQueueActivity::Mailbox
        );
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Steer)
        );
    }

    #[tokio::test]
    async fn mailbox_activity_does_not_overwrite_pending_steer_signal() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let (mut steer_activity_rx, pending_steer) = input_queue
            .subscribe_steer_activity(Some(&turn_state))
            .await;
        assert!(!pending_steer);

        let mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "mailbox activity",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(mail.into(), Default::default())
            .await;
        assert!(matches!(steer_activity_rx.has_changed(), Ok(false)));

        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::UserInput {
                    metadata: UserInputMetadata::default(),
                    content: vec![ResolvedUserInput::text("steer".to_string())],
                    client_id: None,
                }],
            )
            .await;
        let mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "mailbox activity after steer",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(mail.into(), Default::default())
            .await;

        assert!(matches!(steer_activity_rx.has_changed(), Ok(true)));
        assert_eq!(*steer_activity_rx.borrow_and_update(), 1);
    }

    #[tokio::test]
    async fn input_queue_reports_already_pending_steer() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let passive_output: TurnInput = serde_json::from_value(serde_json::json!({
            "ResponseItem": {"type": "function_call_output", "name": "notify", "output": "passive"}
        }))
        .unwrap();
        input_queue
            .extend_pending_input_for_turn_state(&turn_state, vec![passive_output.clone()])
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            None
        );
        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![passive_output.clone()],
            )
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Steer)
        );
        // Consuming the injection must not make later passive context wake a wait.
        input_queue
            .take_pending_input_for_turn_state(&turn_state)
            .await;
        input_queue
            .extend_pending_input_for_turn_state(&turn_state, vec![passive_output])
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            None
        );
        let communication = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "already pending mail",
            /*trigger_turn*/ false,
        );
        input_queue
            .extend_pending_input_for_turn_state(
                &turn_state,
                vec![TurnInput::InterAgentCommunication(communication.into())],
            )
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Mailbox)
        );
        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("already pending".to_string())],
                    client_id: None,
                }],
            )
            .await;

        let (_activity_rx, pending_activity) =
            input_queue.subscribe_activity(Some(&turn_state)).await;

        assert_eq!(pending_activity, Some(InputQueueActivity::Steer));
        let (_steer_activity_rx, pending_steer) = input_queue
            .subscribe_steer_activity(Some(&turn_state))
            .await;
        assert!(pending_steer);
    }

    #[tokio::test]
    async fn shell_completion_signal_wakes_steering_and_clears_after_consumption() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let (mut activity_rx, pending_activity) =
            input_queue.subscribe_activity(Some(&turn_state)).await;
        assert_eq!(pending_activity, None);

        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::UserShellContextReady],
            )
            .await;
        activity_rx
            .changed()
            .await
            .expect("shell result continuation");
        assert_eq!(*activity_rx.borrow_and_update(), InputQueueActivity::Steer);
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Steer)
        );
        assert_eq!(
            input_queue
                .take_pending_input_for_turn_state(&turn_state)
                .await,
            vec![TurnInput::UserShellContextReady.into()]
        );
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            None
        );
    }

    #[tokio::test]
    async fn input_queue_drains_mailbox_in_delivery_order() {
        let input_queue = InputQueue::new();
        let mail_one = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "one",
            /*trigger_turn*/ false,
        );
        let mail_two = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "two",
            /*trigger_turn*/ true,
        );

        input_queue
            .enqueue_mailbox_communication(mail_one.clone().into(), Default::default())
            .await;
        input_queue
            .enqueue_mailbox_communication(mail_two.clone().into(), Default::default())
            .await;

        assert_eq!(
            input_queue.drain_mailbox_input_items().await.0,
            vec![
                TurnInput::InterAgentCommunication(mail_one.into()),
                TurnInput::InterAgentCommunication(mail_two.into())
            ]
        );
        assert!(!input_queue.has_pending_mailbox_items().await);
    }

    #[tokio::test]
    async fn input_queue_uses_unambiguous_trigger_parent_and_first_root() {
        let (parent, peer, root, root2) = (Some("a"), Some("b"), Some("r"), Some("s"));
        for (pending_mails, expected_parent_turn_id, expected_root_turn_id) in [
            (Vec::new(), None, None),
            (vec![(false, Some("q"), root)], None, None),
            (vec![(true, Some(""), root)], None, None),
            (vec![(true, Some("   "), root)], None, None),
            (vec![(true, None, root)], None, None),
            (vec![(true, parent, None)], parent, None),
            (vec![(true, parent, Some(""))], parent, None),
            (vec![(true, parent, root), (true, peer, root)], None, root),
            (vec![(true, parent, root), (true, peer, root2)], None, root),
            (vec![(true, parent, root), (true, None, root)], None, root),
            (
                vec![(true, parent, root), (true, parent, root)],
                parent,
                root,
            ),
            (
                vec![(false, Some("q"), root2), (true, parent, root)],
                parent,
                root,
            ),
        ] {
            let input_queue = InputQueue::new();
            for (trigger_turn, parent_turn_id, root_turn_id) in pending_mails {
                input_queue
                    .enqueue_mailbox_communication(
                        make_mail(AgentPath::root(), AgentPath::root(), "task", trigger_turn)
                            .into(),
                        TurnStartOptions {
                            parent_turn_id: parent_turn_id.map(str::to_string),
                            root_turn_id: root_turn_id.map(str::to_string),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            let (_, start_options) = input_queue.drain_mailbox_input_items().await;
            assert_eq!(
                start_options.parent_turn_id.as_deref(),
                expected_parent_turn_id
            );
            assert_eq!(start_options.root_turn_id.as_deref(), expected_root_turn_id);
        }
    }

    #[tokio::test]
    async fn input_queue_uses_latest_followup_choice_and_ignores_queue_only_mail() {
        use codex_protocol::turn_input::CyberAccessProgram;

        for latest in [Some(CyberAccessProgram::Standard), None] {
            let input_queue = InputQueue::new();
            for (trigger_turn, program) in [
                (true, Some(CyberAccessProgram::DaybreakBlue)),
                (true, latest),
                (false, Some(CyberAccessProgram::DaybreakRed)),
            ] {
                input_queue
                    .enqueue_mailbox_communication(
                        make_mail(AgentPath::root(), AgentPath::root(), "task", trigger_turn)
                            .into(),
                        TurnStartOptions {
                            cyber_access_program: program,
                            ..Default::default()
                        },
                    )
                    .await;
            }
            let (_, start_options) = input_queue.drain_mailbox_input_items().await;
            assert_eq!(start_options.cyber_access_program, latest);
        }
    }

    #[tokio::test]
    async fn input_queue_reports_pending_mailbox_response_item_ids() {
        let input_queue = InputQueue::new();
        let response_item_id = ResponseItemId::with_suffix("amsg", "completion");
        let mut identified_mail = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        identified_mail.id = Some(response_item_id.clone());
        input_queue
            .enqueue_mailbox_communication(identified_mail.into(), TurnStartOptions::default())
            .await;
        input_queue
            .enqueue_mailbox_communication(
                make_mail(
                    AgentPath::root(),
                    AgentPath::try_from("/root/worker").expect("agent path"),
                    "unrelated",
                    /*trigger_turn*/ false,
                )
                .into(),
                TurnStartOptions::default(),
            )
            .await;

        assert_eq!(
            input_queue
                .pending_mailbox_response_item_ids(/*turn_state*/ None)
                .await,
            vec![response_item_id]
        );
    }

    #[tokio::test]
    async fn staged_and_raw_mailbox_response_item_ids_preserve_delivery_order() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let staged_id = ResponseItemId::with_suffix("amsg", "staged");
        let raw_id = ResponseItemId::with_suffix("amsg", "raw");
        let mut staged_mail = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "staged",
            /*trigger_turn*/ false,
        );
        staged_mail.id = Some(staged_id.clone());
        input_queue
            .extend_pending_input_for_turn_state(
                &turn_state,
                vec![TurnInput::InterAgentCommunication(staged_mail.into())],
            )
            .await;
        let mut raw_mail = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "raw",
            /*trigger_turn*/ false,
        );
        raw_mail.id = Some(raw_id.clone());
        input_queue
            .enqueue_mailbox_communication(raw_mail.into(), TurnStartOptions::default())
            .await;

        let (_activity_rx, pending_activity) =
            input_queue.subscribe_activity(Some(&turn_state)).await;
        assert_eq!(pending_activity, Some(InputQueueActivity::Mailbox));
        assert_eq!(
            input_queue
                .pending_mailbox_response_item_ids(Some(&turn_state))
                .await,
            vec![staged_id, raw_id]
        );
    }

    #[tokio::test]
    async fn clearing_pending_requeues_completion_communication() {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .extend_pending_input_for_turn_state(
                active_turn.turn_state.as_ref(),
                vec![
                    TurnInput::UserInput {
                        content: Vec::new(),
                        client_id: None,
                        metadata: UserInputMetadata::default(),
                    },
                    TurnInput::InterAgentCommunication(completion.clone().into()),
                ],
            )
            .await;

        input_queue.clear_pending(&active_turn).await;

        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(completion.into())],
                TurnStartOptions::default(),
            )
        );
    }

    #[tokio::test]
    async fn clearing_pending_preserves_one_persistent_agent_reply_route() {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let route = ContextualUserFragment::into(AgentReplyRoute::until_disabled(
            AgentContextIdentity::V1 {
                agent_id: ThreadId::new(),
                agent_ref: Some(1),
                nickname: Some("Main".to_string()),
                task_path: None,
            },
        ));
        input_queue
            .extend_pending_input_for_turn_state(
                active_turn.turn_state.as_ref(),
                vec![TurnInput::ResponseItem(route.clone().into())],
            )
            .await;

        input_queue.clear_pending(&active_turn).await;

        assert_eq!(
            input_queue.take_queued_items_for_next_turn().await,
            (
                vec![InputQueueEntry::from(TurnInput::ResponseItem(route.into()))],
                TurnStartOptions::default(),
            )
        );
        assert_eq!(
            input_queue.take_queued_items_for_next_turn().await,
            (Vec::new(), TurnStartOptions::default())
        );
    }

    #[tokio::test]
    async fn clearing_pending_requeues_a_drained_completion_lease() {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .enqueue_mailbox_communication(completion.clone().into(), TurnStartOptions::default())
            .await;

        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(
                    completion.clone().into()
                )],
                TurnStartOptions::default(),
            )
        );
        input_queue.clear_pending(&active_turn).await;

        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(completion.into())],
                TurnStartOptions::default(),
            )
        );
    }

    #[tokio::test]
    async fn clearing_pending_restores_a_staged_completion_lease_once() {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .enqueue_mailbox_communication(completion.clone().into(), TurnStartOptions::default())
            .await;
        let (drained, _) = input_queue.drain_mailbox_input_items().await;
        input_queue
            .extend_pending_input_for_turn_state(active_turn.turn_state.as_ref(), drained)
            .await;

        input_queue.clear_pending(&active_turn).await;

        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(completion.into())],
                TurnStartOptions::default(),
            )
        );
    }

    #[tokio::test]
    async fn cancellation_restores_unstarted_leases_in_delivery_order() {
        let input_queue = InputQueue::new();
        let mut first = make_mail(
            AgentPath::try_from("/root/first").expect("agent path"),
            AgentPath::root(),
            "first",
            /*trigger_turn*/ false,
        );
        first.id = Some(new_sub_agent_completion_context_response_item_id());
        let mut second = make_mail(
            AgentPath::try_from("/root/second").expect("agent path"),
            AgentPath::root(),
            "second",
            /*trigger_turn*/ false,
        );
        second.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .enqueue_mailbox_communication(first.clone().into(), TurnStartOptions::default())
            .await;
        input_queue
            .enqueue_mailbox_communication(second.clone().into(), TurnStartOptions::default())
            .await;
        let drained = input_queue.drain_mailbox_input_items().await;
        input_queue.clear_pending(&ActiveTurn::default()).await;

        assert!(matches!(
            input_queue
                .begin_completion_communication_commit(&second)
                .await,
            CompletionCommunicationCommit::AlreadyStarted
        ));
        assert_eq!(input_queue.drain_mailbox_input_items().await, drained);
    }

    #[tokio::test]
    async fn shutdown_drain_extracts_only_queued_completion_communications() {
        let input_queue = InputQueue::new();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        let retained_item = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: Vec::new(),
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        input_queue
            .queue_turn_inputs(vec![
                TurnInput::InterAgentCommunication(completion.clone().into()),
                TurnInput::ResponseItem(retained_item.clone().into()),
            ])
            .await;
        let ordinary = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "ordinary",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(ordinary.clone().into(), TurnStartOptions::default())
            .await;

        let completion_drain = input_queue
            .drain_completion_communications_for_shutdown()
            .await;
        assert_eq!(
            completion_drain.communications,
            vec![PendingAgentMessage::from(completion)]
        );
        assert!(!completion_drain.has_committing);
        assert_eq!(
            input_queue.take_queued_turn_inputs().await,
            vec![InputQueueEntry::from(TurnInput::ResponseItem(
                retained_item.into()
            ))]
        );
        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(ordinary.into())],
                TurnStartOptions::default(),
            )
        );
    }

    #[tokio::test]
    async fn shell_completion_can_wake_without_promoting_passive_agent_mail() {
        let input_queue = InputQueue::new();
        let passive =
            TurnInput::ResponseItem(ResponseItemEnvelope::new(ResponseItem::AgentMessage {
                id: None,
                author: "/root/worker".to_string(),
                recipient: "/root".to_string(),
                content: vec![
                    codex_protocol::models::AgentMessageInputContent::InputText {
                        text: "passive result".to_string(),
                    },
                ],
                internal_chat_message_metadata_passthrough: None,
            }));
        input_queue
            .queue_turn_inputs_for_next_turn(vec![passive.clone()], Default::default())
            .await;
        assert!(!input_queue.has_queued_turn_trigger().await);
        input_queue
            .queue_turn_inputs_for_next_turn(
                vec![TurnInput::UserShellContextReady],
                Default::default(),
            )
            .await;
        assert!(input_queue.has_queued_turn_trigger().await);
        assert_eq!(
            input_queue.take_queued_items_for_next_turn().await,
            (
                vec![passive.into(), TurnInput::UserShellContextReady.into()],
                TurnStartOptions::default()
            ),
        );
        assert!(!input_queue.has_queued_turn_trigger().await);
    }

    #[tokio::test]
    async fn queued_turn_inputs_keep_the_trigger_that_first_requested_the_turn() {
        let input_queue = InputQueue::new();
        let response_item = |text: &str| {
            TurnInput::ResponseItem(
                ResponseItem::Message {
                    status: None,
                    encrypted_content: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: text.to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                }
                .into(),
            )
        };
        input_queue
            .queue_turn_inputs_for_next_turn(
                vec![response_item("first")],
                TurnStartOptions {
                    turn_trigger: Some("agent_wake".to_string()),
                    ..Default::default()
                },
            )
            .await;
        input_queue
            .queue_turn_inputs_for_next_turn(
                vec![response_item("second")],
                TurnStartOptions {
                    turn_trigger: Some("user_shell_wake".to_string()),
                    ..Default::default()
                },
            )
            .await;

        assert_eq!(
            input_queue.take_queued_items_for_next_turn().await,
            (
                vec![
                    response_item("first").into(),
                    response_item("second").into()
                ],
                TurnStartOptions {
                    turn_trigger: Some("agent_wake".to_string()),
                    ..Default::default()
                },
            )
        );
    }

    #[tokio::test]
    async fn deferred_mail_waits_for_the_next_turn_boundary() {
        let input_queue = InputQueue::new();
        let mut mail = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "queued completion",
            /*trigger_turn*/ true,
        );
        mail.defer_to_next_turn = true;
        let expected = vec![TurnInput::InterAgentCommunication(mail.into())];
        let options = TurnStartOptions {
            turn_trigger: Some("agent_wake".to_string()),
            root_turn_id: Some("originating-root-turn".to_string()),
            ..Default::default()
        };
        input_queue
            .queue_turn_inputs_for_next_turn(expected.clone(), options.clone())
            .await;
        let active = Mutex::new(Some(ActiveTurn {
            finishing: Some(tokio_util::sync::CancellationToken::new()),
            ..Default::default()
        }));
        assert_eq!(
            input_queue.get_pending_input(&active).await,
            (Vec::new(), TurnStartOptions::default())
        );
        assert_eq!(input_queue.queued_turn_inputs().await, expected);
        *active.lock().await = None;
        assert_eq!(
            input_queue.get_pending_input(&active).await,
            (
                expected.into_iter().map(InputQueueEntry::from).collect(),
                options
            )
        );
        assert!(input_queue.queued_turn_inputs().await.is_empty());
    }

    #[tokio::test]
    async fn shutdown_drain_reports_a_completion_commit_in_flight() {
        let input_queue = InputQueue::new();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .enqueue_mailbox_communication(completion.clone().into(), TurnStartOptions::default())
            .await;
        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(
                    completion.clone().into()
                )],
                TurnStartOptions::default(),
            )
        );
        assert!(matches!(
            input_queue
                .begin_completion_communication_commit(&completion)
                .await,
            CompletionCommunicationCommit::Started(_)
        ));

        let completion_drain = input_queue
            .drain_completion_communications_for_shutdown()
            .await;

        assert!(completion_drain.communications.is_empty());
        assert!(completion_drain.has_committing);
    }

    #[tokio::test]
    async fn shutdown_drain_restores_an_unstarted_completion_lease() {
        let input_queue = InputQueue::new();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .enqueue_mailbox_communication(completion.clone().into(), TurnStartOptions::default())
            .await;
        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (
                vec![TurnInput::InterAgentCommunication(
                    completion.clone().into()
                )],
                TurnStartOptions::default(),
            )
        );

        let completion_drain = input_queue
            .drain_completion_communications_for_shutdown()
            .await;

        assert_eq!(
            completion_drain.communications,
            vec![PendingAgentMessage::from(completion)]
        );
        assert!(!completion_drain.has_committing);
    }

    #[tokio::test]
    async fn clearing_pending_does_not_requeue_a_committing_completion() {
        let input_queue = InputQueue::new();
        let active_turn = ActiveTurn::default();
        let mut completion = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "done",
            /*trigger_turn*/ false,
        );
        completion.id = Some(new_sub_agent_completion_context_response_item_id());
        input_queue
            .enqueue_mailbox_communication(completion.clone().into(), TurnStartOptions::default())
            .await;
        let _ = input_queue.drain_mailbox_input_items().await;
        let CompletionCommunicationCommit::Started(response_item_id) = input_queue
            .begin_completion_communication_commit(&completion)
            .await
        else {
            panic!("completion commit should start");
        };

        input_queue.clear_pending(&active_turn).await;
        assert!(input_queue.drain_mailbox_input_items().await.0.is_empty());

        input_queue
            .acknowledge_completion_communication(&response_item_id)
            .await;
        assert_eq!(
            input_queue.drain_mailbox_input_items().await,
            (Vec::new(), TurnStartOptions::default(),)
        );
    }

    #[tokio::test]
    async fn input_queue_tracks_pending_trigger_turn_mail() {
        let input_queue = InputQueue::new();

        let queued_mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "queued",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(queued_mail.into(), Default::default())
            .await;
        assert!(!input_queue.has_trigger_turn_mailbox_items().await);

        let trigger_mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "wake",
            /*trigger_turn*/ true,
        );
        input_queue
            .enqueue_mailbox_communication(trigger_mail.into(), Default::default())
            .await;
        assert!(input_queue.has_trigger_turn_mailbox_items().await);
    }
}

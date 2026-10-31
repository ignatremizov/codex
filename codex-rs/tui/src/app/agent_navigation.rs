//! Multi-agent picker navigation and labeling state for the TUI app.
//!
//! This module exists to keep the pure parts of multi-agent navigation out of [`crate::app::App`].
//! It owns the stable spawn-order cache used by the `/subagents` picker, keyboard next/previous
//! navigation, and the contextual footer label for the thread currently being watched.
//!
//! Responsibilities here are intentionally narrow:
//! - remember picker entries and their first-seen order
//! - retain subagent source provenance for deferred MCP startup, independently of editability
//! - answer traversal questions like "what is the next thread?"
//! - derive user-facing picker/footer text from cached thread metadata
//!
//! Responsibilities that stay in `App`:
//! - discovering threads from the backend
//! - deciding which thread is currently displayed
//! - mutating UI state such as switching threads or updating the footer widget
//!
//! The key invariant is that traversal follows first-seen spawn order rather than thread-id sort
//! order. Once a thread id is observed it keeps its historical position even if later closed.
//! Keyboard traversal skips unavailable entries without changing the picker inventory.

use super::agent_observation_display::AgentResponseObservationBinding;
use super::agent_observation_display::AgentResponseObservationDisplay;
use super::agent_observation_display::AgentResponseObservationState;
use crate::multi_agents::AgentPickerThreadEntry;
use crate::multi_agents::SubAgentActivityDisplay;
use crate::multi_agents::format_agent_picker_item_name;
use crate::multi_agents::next_agent_shortcut;
use crate::multi_agents::previous_agent_shortcut;
use codex_app_server_protocol::AgentAlias;
use codex_app_server_protocol::AgentAliasState;
use codex_app_server_protocol::AgentFinalResponseHandling;
use codex_app_server_protocol::AgentResponseHandling;
use codex_app_server_protocol::ServerNotification;
use codex_protocol::MAIN_AGENT_NICKNAME;
use codex_protocol::ThreadId;
use ratatui::text::Span;
use std::collections::HashMap;
use std::collections::HashSet;
use uuid::Uuid;

#[path = "agent_task_paths.rs"]
mod task_paths;

#[path = "agent_activity.rs"]
mod activity;

#[path = "agent_cycle_order.rs"]
mod cycle_order;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AgentAliasEntry {
    pub(crate) agent_ref: u64,
    pub(crate) nickname: Option<String>,
    pub(crate) task_path: Option<String>,
    pub(crate) state: AgentAliasState,
}

/// Small state container for multi-agent picker ordering and labeling.
///
/// `App` owns thread lifecycle and UI side effects. This type keeps the pure rules for stable
/// spawn-order traversal, picker copy, and active-agent labels together and separately testable.
///
/// The core invariant is that `order` records first-seen thread ids exactly once, while `threads`
/// stores the latest known metadata for those ids. Mutation is intentionally funneled through
/// `upsert`, `mark_closed`, and `clear` so those two collections do not drift semantically even
/// if they are temporarily out of sync during teardown races.
#[derive(Debug, Default)]
pub(crate) struct AgentNavigationState {
    /// Latest picker metadata for each tracked thread id.
    threads: HashMap<ThreadId, AgentPickerThreadEntry>,
    /// First-seen order for keyboard cycling. The picker groups waiting threads first.
    order: Vec<ThreadId>,
    /// Immediate parent for each spawned subagent thread.
    parent_threads: HashMap<ThreadId, ThreadId>,
    /// Threads with observed terminal liveness that must not be revived by delayed activity.
    stopped_threads: HashSet<ThreadId>,
    /// Source provenance: cached MCP servers can remain deferred in subagent sessions.
    subagent_threads: HashSet<ThreadId>,
    picker_excluded_threads: HashSet<ThreadId>,
    /// Inactive threads with an approval outstanding in their event store.
    pub(super) pending_approvals: HashSet<ThreadId>,
    /// Thread IDs in the currently rendered picker, so a refresh can restore its cursor by ID.
    pub(super) picker_row_ids: Vec<ThreadId>,
    /// Live response observation keyed by observer, target, and exact/next-turn binding.
    response_observations: AgentResponseObservationState,
    /// Source threads holding response handling for the target's next user-authored turn.
    pending_reserved_prompt_sources: HashMap<ThreadId, ThreadId>,
    /// Durable root-scoped identities keyed by canonical thread UUID.
    aliases: HashMap<ThreadId, AgentAliasEntry>,
    /// Confirmed detach notices already shown in this navigation scope.
    pub(super) announced_detachments: HashSet<ThreadId>,
    /// Detach calls whose lifecycle row owns the user-facing completion notice.
    pub(super) pending_detachment_calls: HashMap<(String, String, String), Vec<ThreadId>>,
    /// Coalesces root refreshes while rejecting replies from a previous session.
    pub(super) picker_refresh: Option<AgentPickerRefreshState>,
    /// Ancestry discovery is queued or needed for a child observed while parked.
    pub(super) needs_discovery: bool,
}

/// Direction of keyboard traversal through the first-seen order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentNavigationDirection {
    /// Move toward the entry that was seen earlier in spawn order, wrapping at the front.
    Previous,
    /// Move toward the entry that was seen later in spawn order, wrapping at the end.
    Next,
}

#[derive(Clone, Copy)]
pub(super) enum AgentPickerThreadVisibility {
    Visible,
    Hidden,
}

impl AgentPickerThreadVisibility {
    pub(super) fn for_notification(notification: &ServerNotification) -> Option<Self> {
        match notification {
            ServerNotification::ThreadArchived(_) => Some(Self::Hidden),
            ServerNotification::ThreadUnarchived(_) => Some(Self::Visible),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct AgentPickerRefreshState {
    pub(super) root: ThreadId,
    request_id: Uuid,
    pub(super) visibility_changed_threads: HashSet<ThreadId>,
    pub(super) liveness_changed_threads: HashSet<ThreadId>,
    pub(super) aliases_changed: bool,
    pub(super) follow_up_requested: bool,
}

impl AgentNavigationState {
    pub(crate) fn mark_subagent(&mut self, thread_id: ThreadId) {
        self.subagent_threads.insert(thread_id);
    }

    pub(crate) fn is_subagent(&self, thread_id: ThreadId) -> bool {
        self.subagent_threads.contains(&thread_id)
    }

    pub(crate) fn begin_picker_refresh(&mut self, thread_id: ThreadId) -> Option<Uuid> {
        if self
            .picker_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.root == thread_id)
        {
            return None;
        }
        let request_id = Uuid::new_v4();
        self.needs_discovery = false;
        self.picker_refresh = Some(AgentPickerRefreshState {
            root: thread_id,
            request_id,
            visibility_changed_threads: HashSet::new(),
            liveness_changed_threads: HashSet::new(),
            aliases_changed: false,
            follow_up_requested: false,
        });
        Some(request_id)
    }

    pub(crate) fn queue_picker_refresh(&mut self, thread_id: ThreadId) -> bool {
        let Some(refresh) = self.picker_refresh.as_mut() else {
            return false;
        };
        if refresh.root != thread_id {
            return false;
        }
        refresh.follow_up_requested = true;
        true
    }

    pub(crate) fn finish_picker_refresh(
        &mut self,
        thread_id: ThreadId,
        request_id: Uuid,
    ) -> Option<AgentPickerRefreshState> {
        if !self
            .picker_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.root == thread_id && refresh.request_id == request_id)
        {
            return None;
        }
        self.picker_refresh.take()
    }

    /// Returns the cached picker entry for a specific thread id.
    ///
    /// Callers use this when they already know which thread they care about and need the last
    /// metadata captured for picker or footer rendering. If a caller assumes every tracked thread
    /// must be present here, shutdown races can turn that assumption into a panic elsewhere, so
    /// this stays optional.
    pub(crate) fn get(&self, thread_id: &ThreadId) -> Option<&AgentPickerThreadEntry> {
        self.threads.get(thread_id)
    }

    pub(crate) fn is_running(&self, thread_id: ThreadId) -> bool {
        self.threads
            .get(&thread_id)
            .is_some_and(|entry| entry.is_running && !entry.is_closed)
    }

    pub(crate) fn alias(&self, thread_id: ThreadId) -> Option<&AgentAliasEntry> {
        self.aliases.get(&thread_id)
    }

    pub(crate) fn root_thread_id(&self) -> Option<ThreadId> {
        self.aliases.iter().find_map(|(thread_id, alias)| {
            (alias.agent_ref == 1 && alias.state != AgentAliasState::Transferred)
                .then_some(*thread_id)
        })
    }

    pub(crate) fn thread_id_for_ref(&self, agent_ref: u64) -> Option<ThreadId> {
        self.aliases.iter().find_map(|(thread_id, alias)| {
            (alias.agent_ref == agent_ref && alias.state != AgentAliasState::Transferred)
                .then_some(*thread_id)
        })
    }

    pub(crate) fn thread_id_for_nickname(&self, nickname: &str) -> Option<ThreadId> {
        if nickname.eq_ignore_ascii_case(MAIN_AGENT_NICKNAME) {
            return self.root_thread_id();
        }
        self.aliases.iter().find_map(|(thread_id, alias)| {
            (alias.nickname.as_deref() == Some(nickname)
                && alias.state != AgentAliasState::Transferred)
                .then_some(*thread_id)
        })
    }

    pub(crate) fn control_selector(&self, thread_id: ThreadId) -> Option<String> {
        self.aliases.get(&thread_id).map(|alias| {
            if alias.agent_ref == 1 {
                MAIN_AGENT_NICKNAME.to_string()
            } else {
                alias.agent_ref.to_string()
            }
        })
    }

    pub(crate) fn replace_aliases(&mut self, aliases: Vec<AgentAlias>) {
        if let Some(refresh) = &mut self.picker_refresh {
            refresh.aliases_changed = true;
        }
        let aliases = aliases
            .into_iter()
            .filter_map(|alias| {
                let thread_id = ThreadId::from_string(&alias.thread_id).ok()?;
                let agent_ref = alias
                    .agent_ref
                    .parse::<u64>()
                    .ok()
                    .filter(|value| *value > 0)?;
                Some((
                    thread_id,
                    AgentAliasEntry {
                        agent_ref,
                        nickname: alias.nickname,
                        task_path: alias.task_path,
                        state: alias.state,
                    },
                ))
            })
            .collect::<HashMap<_, _>>();
        for (thread_id, alias) in &aliases {
            if alias.state == AgentAliasState::Active {
                self.announced_detachments.remove(thread_id);
            }
            if alias.agent_ref == 1 && alias.state != AgentAliasState::Transferred {
                self.parent_threads.remove(thread_id);
            }
            if let Some(entry) = self.threads.get_mut(thread_id) {
                // A durable alias is the authoritative user-facing nickname. In particular, an
                // adoption may intentionally omit a colliding historical nickname rather than
                // exposing a label that resolves to another agent.
                entry.agent_nickname.clone_from(&alias.nickname);
            }
        }
        self.aliases = aliases;
    }

    pub(crate) fn upsert_alias(
        &mut self,
        thread_id: ThreadId,
        agent_ref: u64,
        nickname: Option<String>,
        state: AgentAliasState,
    ) {
        if let Some(refresh) = &mut self.picker_refresh {
            refresh.aliases_changed = true;
            refresh.liveness_changed_threads.insert(thread_id);
            refresh.follow_up_requested = true;
        }
        if state == AgentAliasState::Active {
            self.announced_detachments.remove(&thread_id);
        }
        if agent_ref == 1 && state != AgentAliasState::Transferred {
            self.parent_threads.remove(&thread_id);
        }
        if let Some(entry) = self.threads.get_mut(&thread_id) {
            entry.agent_nickname.clone_from(&nickname);
        }
        self.aliases.insert(
            thread_id,
            AgentAliasEntry {
                agent_ref,
                nickname,
                task_path: self
                    .aliases
                    .get(&thread_id)
                    .and_then(|alias| alias.task_path.clone()),
                state,
            },
        );
        self.order_by_agent_ref();
    }

    pub(crate) fn authoritative_nickname(
        &self,
        thread_id: ThreadId,
        metadata_nickname: Option<String>,
    ) -> Option<String> {
        self.aliases
            .get(&thread_id)
            .map_or(metadata_nickname, |alias| alias.nickname.clone())
    }

    /// Reconciles cold-discovered row order with durable root-scoped spawn/adoption order.
    pub(crate) fn order_by_agent_ref(&mut self) {
        let previous_positions = self
            .order
            .iter()
            .enumerate()
            .map(|(index, thread_id)| (*thread_id, index))
            .collect::<HashMap<_, _>>();
        let aliases = &self.aliases;
        self.order.sort_by_key(|thread_id| {
            (
                aliases
                    .get(thread_id)
                    .map_or(u64::MAX, |alias| alias.agent_ref),
                previous_positions
                    .get(thread_id)
                    .copied()
                    .unwrap_or(usize::MAX),
            )
        });
    }

    /// Returns whether the picker cache currently knows about any threads.
    ///
    /// This is the cheapest way for `App` to decide whether opening the picker should show "No
    /// agents available yet." rather than constructing picker rows from an empty state.
    pub(crate) fn is_empty(&self) -> bool {
        self.threads
            .keys()
            .all(|thread_id| self.picker_excluded_threads.contains(thread_id))
    }

    /// Inserts or updates a picker entry while preserving first-seen traversal order.
    ///
    /// The key invariant of this module is enforced here: a thread id is appended to `order` only
    /// the first time it is seen. Later updates may change nickname, role, or closed state, but
    /// they must not move the thread in the cycle or keyboard navigation would feel unstable.
    /// Missing nickname or role values mean the producer had no update, so they preserve any
    /// identity learned from an earlier thread read or picker refresh.
    pub(crate) fn upsert(
        &mut self,
        thread_id: ThreadId,
        agent_nickname: Option<String>,
        agent_role: Option<String>,
        is_closed: bool,
    ) {
        if !self.threads.contains_key(&thread_id) {
            self.order.push(thread_id);
        }
        let (
            previous_agent_nickname,
            previous_agent_role,
            previous_agent_path,
            previous_is_running,
        ) = self
            .threads
            .get(&thread_id)
            .map(|entry| {
                (
                    entry.agent_nickname.clone(),
                    entry.agent_role.clone(),
                    entry.agent_path.clone(),
                    entry.is_running,
                )
            })
            .unwrap_or((None, None, None, false));
        self.threads.insert(
            thread_id,
            AgentPickerThreadEntry {
                agent_nickname: agent_nickname.or(previous_agent_nickname),
                agent_role: agent_role.or(previous_agent_role),
                agent_path: previous_agent_path,
                is_running: previous_is_running && !is_closed,
                is_closed,
            },
        );
    }

    pub(crate) fn record_sub_agent_activity(&mut self, activity: SubAgentActivityDisplay) {
        self.note_live_agent_status(activity.thread_id);
        if !self.threads.contains_key(&activity.thread_id) {
            self.order.push(activity.thread_id);
        }
        let entry =
            self.threads
                .entry(activity.thread_id)
                .or_insert_with(|| AgentPickerThreadEntry {
                    agent_nickname: None,
                    agent_role: None,
                    agent_path: None,
                    is_running: false,
                    is_closed: false,
                });
        entry.agent_path = Some(activity.agent_path);
        if activity.is_running_hint
            && !entry.is_closed
            && !self.stopped_threads.contains(&activity.thread_id)
        {
            entry.is_running = true;
        } else {
            entry.is_running = false;
            self.stopped_threads.insert(activity.thread_id);
        }
    }

    pub(crate) fn mark_running(&mut self, thread_id: ThreadId) {
        self.response_observations.mark_target_running(thread_id);
        self.pending_reserved_prompt_sources.remove(&thread_id);
        if self
            .threads
            .get(&thread_id)
            .is_some_and(|entry| entry.is_closed)
        {
            return;
        }
        self.stopped_threads.remove(&thread_id);
        self.set_running(thread_id, /*is_running*/ true);
    }

    pub(crate) fn mark_stopped(&mut self, thread_id: ThreadId) {
        self.stopped_threads.insert(thread_id);
        self.set_running(thread_id, /*is_running*/ false);
    }

    pub(crate) fn set_running(&mut self, thread_id: ThreadId, is_running: bool) {
        self.note_live_agent_status(thread_id);
        if !is_running {
            self.response_observations.mark_target_stopped(thread_id);
        }
        if let Some(entry) = self.threads.get_mut(&thread_id) {
            entry.is_running = is_running;
        }
    }

    pub(crate) fn set_agent_path(&mut self, thread_id: ThreadId, agent_path: Option<String>) {
        if let Some(agent_path) = agent_path
            && let Some(entry) = self.threads.get_mut(&thread_id)
        {
            entry.agent_path = Some(agent_path);
        }
    }

    pub(crate) fn set_parent_thread_id(
        &mut self,
        thread_id: ThreadId,
        parent_thread_id: Option<ThreadId>,
    ) {
        match parent_thread_id {
            Some(parent_thread_id) => {
                self.parent_threads.insert(thread_id, parent_thread_id);
            }
            None => {
                self.parent_threads.remove(&thread_id);
            }
        }
    }

    pub(crate) fn parent_thread_id(&self, thread_id: ThreadId) -> Option<ThreadId> {
        self.parent_threads.get(&thread_id).copied()
    }

    pub(crate) fn child_count(&self, thread_id: ThreadId) -> usize {
        self.parent_threads
            .values()
            .filter(|parent_thread_id| **parent_thread_id == thread_id)
            .count()
    }

    pub(crate) fn depth(&self, thread_id: ThreadId) -> usize {
        let mut depth = 0;
        let mut current = thread_id;
        let mut visited = HashSet::new();
        while visited.insert(current) {
            let Some(parent) = self.parent_thread_id(current) else {
                break;
            };
            depth += 1;
            current = parent;
        }
        depth
    }

    pub(crate) fn display_name(
        &self,
        thread_id: ThreadId,
        primary_thread_id: Option<ThreadId>,
    ) -> String {
        let is_primary = primary_thread_id == Some(thread_id);
        let mut label = self
            .threads
            .get(&thread_id)
            .map(|entry| {
                if !is_primary
                    && entry.agent_nickname.is_none()
                    && entry.agent_role.is_none()
                    && let Some(agent_path) = entry
                        .agent_path
                        .as_deref()
                        .filter(|agent_path| !agent_path.trim().is_empty())
                {
                    return agent_path.trim().to_string();
                }
                format_agent_picker_item_name(
                    entry.agent_nickname.as_deref(),
                    entry.agent_role.as_deref(),
                    is_primary,
                )
            })
            .unwrap_or_else(|| {
                format_agent_picker_item_name(
                    /*agent_nickname*/ None, /*agent_role*/ None, is_primary,
                )
            });
        if let Some(task_path) = self
            .alias(thread_id)
            .and_then(|alias| alias.task_path.as_deref())
        {
            label.push(' ');
            label.push_str(task_path);
        }
        label
    }

    pub(crate) fn note_response_observation(
        &mut self,
        observer: ThreadId,
        target: ThreadId,
        binding: AgentResponseObservationBinding,
        response_handling: Option<AgentResponseHandling>,
    ) {
        self.response_observations
            .note(observer, target, binding, response_handling);
    }

    pub(crate) fn replace_user_final_response_observation(
        &mut self,
        observer: ThreadId,
        target: ThreadId,
        binding: AgentResponseObservationBinding,
        final_response: AgentFinalResponseHandling,
    ) {
        self.response_observations.replace_final_response(
            observer,
            target,
            binding,
            final_response,
        );
    }

    #[cfg(test)]
    pub(crate) fn has_wake_subscription(&self, observer: ThreadId, target: ThreadId) -> bool {
        self.response_observations.has_wake(observer, target)
    }

    pub(crate) fn response_observation(
        &self,
        observer: ThreadId,
        target: ThreadId,
    ) -> Option<AgentResponseObservationDisplay> {
        self.response_observations.get(observer, target)
    }

    pub(crate) fn clear_response_observation(&mut self, observer: ThreadId, target: ThreadId) {
        self.response_observations.remove(observer, target);
    }

    pub(crate) fn clear_response_observation_binding(
        &mut self,
        observer: ThreadId,
        target: ThreadId,
        binding: AgentResponseObservationBinding,
    ) {
        self.response_observations
            .remove_binding(observer, target, binding);
    }

    pub(crate) fn reserve_prompt_response(&mut self, source: ThreadId, target: ThreadId) {
        self.pending_reserved_prompt_sources.insert(target, source);
    }

    pub(crate) fn reserved_prompt_source(&self, target: ThreadId) -> Option<ThreadId> {
        self.pending_reserved_prompt_sources.get(&target).copied()
    }

    pub(crate) fn clear_reserved_prompt_response(&mut self, target: ThreadId) {
        self.pending_reserved_prompt_sources.remove(&target);
    }

    /// Marks a thread as closed without removing it from the traversal cache.
    ///
    /// Closed threads stay in the picker and in spawn order so users can still review them and so
    /// reopening a thread restores its original traversal position. Keyboard shortcuts skip closed
    /// entries; explicit picker selection can still inspect their history.
    pub(crate) fn mark_closed(&mut self, thread_id: ThreadId) {
        self.note_live_agent_status(thread_id);
        if let Some(entry) = self.threads.get_mut(&thread_id) {
            entry.is_closed = true;
            entry.is_running = false;
        } else {
            self.upsert(
                thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
                /*is_closed*/ true,
            );
        }
        self.response_observations.remove_thread(thread_id);
        self.pending_reserved_prompt_sources.remove(&thread_id);
    }

    /// Drops all cached picker state.
    ///
    /// This is used when `App` tears down thread event state and needs the picker cache to return
    /// to a pristine single-session state.
    pub(crate) fn clear(&mut self) {
        self.subagent_threads.clear();
        self.threads.clear();
        self.order.clear();
        self.parent_threads.clear();
        self.stopped_threads.clear();
        self.picker_excluded_threads.clear();
        self.pending_approvals.clear();
        self.picker_row_ids.clear();
        self.response_observations.clear();
        self.pending_reserved_prompt_sources.clear();
        self.aliases.clear();
        self.announced_detachments.clear();
        self.pending_detachment_calls.clear();
        self.picker_refresh = None;
        self.needs_discovery = false;
    }

    /// Retains durable identities but retires activity and process-local response routes.
    pub(crate) fn clear_runtime_state(&mut self, owns: impl Fn(ThreadId) -> bool) {
        self.pending_detachment_calls
            .retain(|(source, _, _), targets| {
                !ThreadId::from_string(source).is_ok_and(&owns)
                    && !targets.iter().copied().any(&owns)
            });
        for (&id, entry) in &mut self.threads {
            if owns(id) {
                self.stopped_threads.insert(id);
                self.response_observations.remove_thread(id);
                entry.is_running = false;
            }
        }
        self.pending_approvals.retain(|id| !owns(*id));
        self.pending_reserved_prompt_sources
            .retain(|target, source| !owns(*target) && !owns(*source));
        if self
            .picker_refresh
            .as_ref()
            .is_some_and(|job| owns(job.root))
        {
            self.picker_refresh = None;
        }
    }

    /// Removes a tracked thread entirely from picker metadata and traversal order.
    ///
    /// This is reserved for entries that were only discovered opportunistically and never became
    /// replayable local threads. Keeping those around after the backend confirms they are gone
    /// would leave ghost rows in `/subagents`.
    pub(crate) fn remove(&mut self, thread_id: ThreadId) {
        self.announced_detachments.remove(&thread_id);
        self.pending_detachment_calls.retain(|_, targets| {
            targets.retain(|target| *target != thread_id);
            !targets.is_empty()
        });
        self.subagent_threads.remove(&thread_id);
        self.threads.remove(&thread_id);
        self.order.retain(|candidate| *candidate != thread_id);
        self.parent_threads.remove(&thread_id);
        self.stopped_threads.remove(&thread_id);
        self.picker_excluded_threads.remove(&thread_id);
        self.response_observations.remove_thread(thread_id);
        self.pending_reserved_prompt_sources.remove(&thread_id);
    }

    /// Returns whether there is at least one tracked thread other than the primary one.
    ///
    /// `App` uses this to decide whether the picker should be available even when the collaboration
    /// feature flag is currently disabled, because already-existing sub-agent threads should remain
    /// inspectable.
    pub(crate) fn has_non_primary_thread(&self, primary_thread_id: Option<ThreadId>) -> bool {
        self.threads.keys().any(|thread_id| {
            Some(*thread_id) != primary_thread_id
                && !self.picker_excluded_threads.contains(thread_id)
        })
    }

    /// Returns live picker rows in the same order users cycle through them.
    ///
    /// The `order` vector is intentionally historical and may briefly contain thread ids that no
    /// longer have cached metadata, so this filters through the map instead of assuming both
    /// collections are perfectly synchronized.
    pub(crate) fn ordered_threads(&self) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.order
            .iter()
            .filter_map(|thread_id| self.threads.get(thread_id).map(|entry| (*thread_id, entry)))
            .collect()
    }

    pub(crate) fn visible_threads(&self) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.ordered_threads()
            .into_iter()
            .filter(|(thread_id, _)| !self.picker_excluded_threads.contains(thread_id))
            .collect()
    }

    pub(super) fn pending_approval_threads(&self) -> impl Iterator<Item = ThreadId> + '_ {
        self.order.iter().copied().filter(|id| {
            self.pending_approvals.contains(id) && !self.picker_excluded_threads.contains(id)
        })
    }

    pub(crate) fn set_picker_thread_visibility(
        &mut self,
        thread_id: ThreadId,
        visibility: AgentPickerThreadVisibility,
    ) {
        let track_hidden = self.threads.contains_key(&thread_id) || self.picker_refresh.is_some();
        match visibility {
            AgentPickerThreadVisibility::Visible => self.picker_excluded_threads.remove(&thread_id),
            AgentPickerThreadVisibility::Hidden => {
                self.mark_stopped(thread_id);
                track_hidden && self.picker_excluded_threads.insert(thread_id)
            }
        };
        if let Some(refresh) = self.picker_refresh.as_mut() {
            refresh.visibility_changed_threads.insert(thread_id);
        }
    }

    pub(crate) fn prune_untracked_picker_exclusions(&mut self) {
        self.picker_excluded_threads
            .retain(|thread_id| self.threads.contains_key(thread_id));
    }

    pub(crate) fn ordered_path_backed_subagent_threads(
        &self,
        primary_thread_id: Option<ThreadId>,
    ) -> Vec<(ThreadId, &AgentPickerThreadEntry)> {
        self.visible_threads()
            .into_iter()
            .filter(|(thread_id, entry)| {
                Some(*thread_id) != primary_thread_id
                    && entry
                        .agent_path
                        .as_deref()
                        .is_some_and(|agent_path| !agent_path.trim().is_empty())
            })
            .collect()
    }

    /// Returns tracked thread ids in first-seen order.
    pub(crate) fn tracked_thread_ids(&self) -> Vec<ThreadId> {
        self.ordered_threads()
            .into_iter()
            .map(|(thread_id, _)| thread_id)
            .collect()
    }

    /// Returns the adjacent thread id for keyboard navigation in stable spawn order.
    ///
    /// The caller must pass the thread whose transcript is actually being shown to the user, not
    /// just whichever thread bookkeeping most recently marked active. If the wrong current thread
    /// is supplied, next/previous navigation will jump in a way that feels nondeterministic even
    /// though the cache itself is correct.
    pub(crate) fn adjacent_thread_id(
        &self,
        current_displayed_thread_id: Option<ThreadId>,
        direction: AgentNavigationDirection,
        is_available: impl Fn(ThreadId) -> bool,
    ) -> Option<ThreadId> {
        let current_thread_id = current_displayed_thread_id?;
        let current_idx = self
            .order
            .iter()
            .position(|thread_id| *thread_id == current_thread_id)?;
        (1..self.order.len()).find_map(|offset| {
            let idx = match direction {
                AgentNavigationDirection::Next => (current_idx + offset) % self.order.len(),
                AgentNavigationDirection::Previous => {
                    (current_idx + self.order.len() - offset) % self.order.len()
                }
            };
            let thread_id = self.order[idx];
            (self.threads.contains_key(&thread_id)
                && !self.picker_excluded_threads.contains(&thread_id)
                && is_available(thread_id))
            .then_some(thread_id)
        })
    }

    /// Derives the contextual footer label for the currently displayed thread.
    ///
    /// This intentionally returns `None` until there is more than one tracked thread so
    /// single-thread sessions do not waste footer space restating the obvious. When metadata for
    /// the displayed thread is missing, the label falls back to the same generic naming rules used
    /// by the picker.
    pub(crate) fn active_agent_label(
        &self,
        current_displayed_thread_id: Option<ThreadId>,
        primary_thread_id: Option<ThreadId>,
    ) -> Option<String> {
        if self.threads.len() <= 1 {
            return None;
        }

        let thread_id = current_displayed_thread_id?;
        let label = self.display_name(thread_id, primary_thread_id);
        let has_path_label = primary_thread_id != Some(thread_id)
            && self.threads.get(&thread_id).is_some_and(|entry| {
                entry.agent_nickname.is_none()
                    && entry.agent_role.is_none()
                    && entry
                        .agent_path
                        .as_deref()
                        .is_some_and(|agent_path| !agent_path.trim().is_empty())
            });
        Some(if has_path_label {
            format!("`{label}`")
        } else {
            label
        })
    }

    /// Builds the `/subagents` picker subtitle from the same canonical bindings used by key handling.
    ///
    /// Keeping this text derived from the actual shortcut helpers prevents the picker copy from
    /// drifting if the bindings ever change on one platform.
    pub(crate) fn picker_subtitle() -> String {
        let previous: Span<'static> = previous_agent_shortcut().into();
        let next: Span<'static> = next_agent_shortcut().into();
        format!(
            "Select an agent to watch. {} previous, {} next.",
            previous.content, next.content
        )
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn ordered_thread_ids(state: &AgentNavigationState) -> Vec<ThreadId> {
        state
            .ordered_threads()
            .into_iter()
            .map(|(thread_id, _)| thread_id)
            .collect()
    }

    fn populated_state() -> (AgentNavigationState, ThreadId, ThreadId, ThreadId) {
        let mut state = AgentNavigationState::default();
        let main_thread_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000101").expect("valid thread");
        let first_agent_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000102").expect("valid thread");
        let second_agent_id =
            ThreadId::from_string("00000000-0000-0000-0000-000000000103").expect("valid thread");

        state.upsert(
            main_thread_id,
            /*agent_nickname*/ None,
            /*agent_role*/ None,
            /*is_closed*/ false,
        );
        state.upsert(
            first_agent_id,
            Some("Robie".to_string()),
            Some("explorer".to_string()),
            /*is_closed*/ false,
        );
        state.upsert(
            second_agent_id,
            Some("Bob".to_string()),
            Some("worker".to_string()),
            /*is_closed*/ false,
        );

        (state, main_thread_id, first_agent_id, second_agent_id)
    }

    #[test]
    fn upsert_preserves_first_seen_order() {
        let (mut state, main_thread_id, first_agent_id, second_agent_id) = populated_state();

        state.upsert(
            first_agent_id,
            Some("Robie".to_string()),
            Some("worker".to_string()),
            /*is_closed*/ true,
        );

        assert_eq!(
            ordered_thread_ids(&state),
            vec![main_thread_id, first_agent_id, second_agent_id]
        );
    }

    #[test]
    fn subagent_source_metadata_survives_updates_and_is_removed_with_the_thread() {
        let (mut state, main_thread_id, first_agent_id, second_agent_id) = populated_state();
        state.mark_subagent(first_agent_id);
        state.mark_subagent(second_agent_id);
        state.mark_closed(first_agent_id);
        assert_eq!(
            [main_thread_id, first_agent_id, second_agent_id].map(|id| state.is_subagent(id)),
            [false, true, true]
        );
        state.remove(first_agent_id);
        assert_eq!(
            [first_agent_id, second_agent_id].map(|id| state.is_subagent(id)),
            [false, true]
        );
        state.clear();
        assert!(!state.is_subagent(second_agent_id));
    }

    #[test]
    fn parent_thread_id_tracks_immediate_parent_until_removal() {
        let (mut state, main_thread_id, first_agent_id, second_agent_id) = populated_state();

        state.set_parent_thread_id(first_agent_id, Some(main_thread_id));
        state.set_parent_thread_id(second_agent_id, Some(first_agent_id));

        assert_eq!(
            state.parent_thread_id(second_agent_id),
            Some(first_agent_id)
        );
        state.remove(first_agent_id);
        assert_eq!(state.parent_thread_id(first_agent_id), None);
        assert_eq!(
            state.parent_thread_id(second_agent_id),
            Some(first_agent_id)
        );
        state.clear();
        assert_eq!(state.parent_thread_id(second_agent_id), None);
    }

    #[test]
    fn wake_subscriptions_are_observer_relative_and_end_with_the_target_turn() {
        let (mut state, main_thread_id, first_agent_id, second_agent_id) = populated_state();

        state.note_response_observation(
            main_thread_id,
            first_agent_id,
            AgentResponseObservationBinding::Bound,
            Some(AgentResponseHandling::Wake),
        );
        state.note_response_observation(
            first_agent_id,
            second_agent_id,
            AgentResponseObservationBinding::Bound,
            Some(AgentResponseHandling::Wake),
        );

        assert!(state.has_wake_subscription(main_thread_id, first_agent_id));
        assert!(state.has_wake_subscription(first_agent_id, second_agent_id));
        assert!(!state.has_wake_subscription(main_thread_id, second_agent_id));

        state.mark_stopped(first_agent_id);

        assert!(!state.has_wake_subscription(main_thread_id, first_agent_id));
        assert!(
            state.has_wake_subscription(first_agent_id, second_agent_id),
            "an observer's own turn ending must not cancel its target subscription"
        );

        state.mark_closed(first_agent_id);

        assert!(!state.has_wake_subscription(first_agent_id, second_agent_id));

        state.note_response_observation(
            main_thread_id,
            second_agent_id,
            AgentResponseObservationBinding::NextTurn,
            Some(AgentResponseHandling::Wake),
        );
        state.mark_stopped(second_agent_id);
        assert!(state.has_wake_subscription(main_thread_id, second_agent_id));
        state.mark_running(second_agent_id);
        state.mark_stopped(second_agent_id);
        assert!(!state.has_wake_subscription(main_thread_id, second_agent_id));
    }

    #[test]
    fn upsert_preserves_known_identity_when_update_omits_metadata() {
        let mut state = AgentNavigationState::default();
        let thread_id = ThreadId::new();
        state.upsert(
            thread_id,
            Some("Herschel".to_string()),
            Some("default".to_string()),
            /*is_closed*/ true,
        );
        state.mark_subagent(thread_id);
        state.set_agent_path(thread_id, Some("/root/reviewer".into()));

        state.upsert(
            thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
            /*is_closed*/ false,
        );

        assert_eq!(
            state.get(&thread_id),
            Some(&AgentPickerThreadEntry {
                agent_nickname: Some("Herschel".to_string()),
                agent_role: Some("default".to_string()),
                agent_path: Some("/root/reviewer".into()),
                is_running: false,
                is_closed: false,
            })
        );
        assert!(state.is_subagent(thread_id));
    }

    #[test]
    fn picker_refresh_rejects_responses_from_before_clear() {
        let mut state = AgentNavigationState::default();
        let thread_id = ThreadId::new();
        let stale_request = state
            .begin_picker_refresh(thread_id)
            .expect("first picker refresh");

        assert_eq!(state.begin_picker_refresh(thread_id), None);
        state.clear();
        let current_request = state
            .begin_picker_refresh(thread_id)
            .expect("refresh after session reset");

        assert!(
            state
                .finish_picker_refresh(thread_id, stale_request)
                .is_none()
        );
        assert!(
            state
                .finish_picker_refresh(thread_id, current_request)
                .is_some()
        );
        state.set_picker_thread_visibility(ThreadId::new(), AgentPickerThreadVisibility::Hidden);
        assert!(state.picker_excluded_threads.is_empty());
    }

    #[test]
    fn adjacent_thread_id_wraps_in_spawn_order() {
        let (state, main_thread_id, first_agent_id, second_agent_id) = populated_state();

        assert_eq!(
            state.adjacent_thread_id(
                Some(second_agent_id),
                AgentNavigationDirection::Next,
                |_| true,
            ),
            Some(main_thread_id)
        );
        assert_eq!(
            state.adjacent_thread_id(
                Some(second_agent_id),
                AgentNavigationDirection::Previous,
                |_| true,
            ),
            Some(first_agent_id)
        );
        assert_eq!(
            state.adjacent_thread_id(
                Some(main_thread_id),
                AgentNavigationDirection::Previous,
                |_| true,
            ),
            Some(second_agent_id)
        );

        let mut state = state;
        state.set_agent_path(first_agent_id, Some("/root/first".to_string()));
        state.set_picker_thread_visibility(first_agent_id, AgentPickerThreadVisibility::Hidden);
        assert!(
            state
                .ordered_path_backed_subagent_threads(Some(main_thread_id))
                .is_empty()
        );
    }

    #[test]
    fn picker_subtitle_mentions_shortcuts() {
        let previous: Span<'static> = previous_agent_shortcut().into();
        let next: Span<'static> = next_agent_shortcut().into();
        let subtitle = AgentNavigationState::picker_subtitle();

        assert!(subtitle.contains(previous.content.as_ref()));
        assert!(subtitle.contains(next.content.as_ref()));
    }

    #[test]
    fn active_agent_label_tracks_current_thread() {
        let (state, main_thread_id, first_agent_id, _) = populated_state();

        assert_eq!(
            state.active_agent_label(Some(first_agent_id), Some(main_thread_id)),
            Some("Robie [explorer]".to_string())
        );
        assert_eq!(
            state.active_agent_label(Some(main_thread_id), Some(main_thread_id)),
            Some("Main [default]".to_string())
        );
    }
}
#[cfg(test)]
#[path = "agent_navigation_tests.rs"]
mod alias_tests;

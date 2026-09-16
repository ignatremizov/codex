use crate::agent::types::AgentMetadata;
use crate::config::Config;
use crate::environment_selection::TurnEnvironmentSnapshot;
use codex_protocol::AgentPath;
use codex_protocol::MAIN_AGENT_NICKNAME;
use codex_protocol::ThreadId;
use codex_protocol::error::AgentErrorContext;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnEnvironmentSelection;
use rand::prelude::IndexedRandom;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::Semaphore;

#[path = "registry_metadata_replacement.rs"]
mod metadata_replacement;

/// This structure is used to add some limits on the multi-agent capabilities for Codex. In
/// the current implementation, it limits:
/// * Total number of sub-agents (i.e. threads) per user session
///
/// This structure is shared by all agents in the same user session (because the `LocalAgentControl`
/// is).
#[derive(Default)]
pub(crate) struct AgentRegistry {
    active_agents: Mutex<ActiveAgents>,
    total_count: AtomicUsize,
}

#[derive(Default)]
struct ActiveAgents {
    agent_tree: HashMap<String, AgentMetadata>,
    thread_paths: HashMap<ThreadId, RegisteredAgent>,
    used_agent_nicknames: HashSet<String>,
    durable_agent_nicknames: HashSet<String>,
    nickname_reset_count: usize,
    /// Retain the same gate while any registration or in-flight submission owns it.
    submission_gates: HashMap<ThreadId, Weak<Semaphore>>,
    /// A metadata transaction retains both paths even if its registration is removed.
    metadata_reservations: HashMap<String, Arc<()>>,
}

/// Effective configuration and executor bindings retained while a child's runtime is unloaded.
#[derive(Clone)]
pub(crate) struct EvictedEnvironments {
    pub(crate) instance_id: uuid::Uuid,
    pub(crate) history_mode: codex_protocol::protocol::ThreadHistoryMode,
    pub(crate) config: Arc<Config>,
    pub(crate) has_independent_service_tier: bool,
    pub(crate) selections: Vec<TurnEnvironmentSelection>,
    pub(crate) bindings: TurnEnvironmentSnapshot,
}

#[derive(Clone)]
struct RegisteredAgent {
    path: String,
    evicted_environments: Option<EvictedEnvironments>,
    evicted_status: Option<AgentStatus>,
    submission: Arc<AgentSubmission>,
}

/// Registration identity and the shared gate ordering accepted recipient input.
pub(crate) struct AgentSubmission {
    pub(crate) semaphore: Arc<Semaphore>,
    registered: bool,
}

impl RegisteredAgent {
    fn new(path: String, semaphore: Arc<Semaphore>) -> Self {
        Self {
            path,
            evicted_environments: None,
            evicted_status: None,
            submission: Arc::new(AgentSubmission {
                semaphore,
                registered: true,
            }),
        }
    }
}

impl ActiveAgents {
    fn submission_gate(&mut self, thread_id: ThreadId) -> Arc<Semaphore> {
        self.submission_gates
            .retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = self
            .submission_gates
            .get(&thread_id)
            .and_then(Weak::upgrade)
        {
            return gate;
        }
        let gate = Arc::new(Semaphore::new(/*permits*/ 1));
        self.submission_gates
            .insert(thread_id, Arc::downgrade(&gate));
        gate
    }
}

fn format_agent_nickname(name: &str, nickname_reset_count: usize) -> String {
    match nickname_reset_count {
        0 => name.to_string(),
        reset_count => {
            let value = reset_count + 1;
            let suffix = match value % 100 {
                11..=13 => "th",
                _ => match value % 10 {
                    1 => "st", // codespell:ignore
                    2 => "nd", // codespell:ignore
                    3 => "rd", // codespell:ignore
                    _ => "th", // codespell:ignore
                },
            };
            format!("{name} the {value}{suffix}")
        }
    }
}

fn session_depth(session_source: &SessionSource) -> i32 {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { depth, .. }) => *depth,
        SessionSource::SubAgent(_) => 0,
        _ => 0,
    }
}

pub(crate) fn next_thread_spawn_depth(session_source: &SessionSource) -> i32 {
    session_depth(session_source).saturating_add(1)
}

pub(crate) fn exceeds_thread_spawn_depth_limit(depth: i32, max_depth: i32) -> bool {
    depth > max_depth
}

impl AgentRegistry {
    pub(crate) fn reserve_spawn_slot(
        self: &Arc<Self>,
        max_threads: Option<usize>,
    ) -> Result<SpawnReservation> {
        if let Some(max_threads) = max_threads {
            if !self.try_increment_spawned(max_threads) {
                return Err(
                    CodexErr::new(CodexErrorDetails::AgentLimitReached { max_threads })
                        .with_agent_context(AgentErrorContext::RegistryCapacity),
                );
            }
        } else {
            self.total_count.fetch_add(1, Ordering::AcqRel);
        }
        Ok(SpawnReservation {
            state: Arc::clone(self),
            active: true,
            reserved_agent_nickname: None,
            reserved_agent_path: None,
        })
    }

    pub(crate) fn release_spawned_thread(&self, thread_id: ThreadId) {
        let removed_counted_agent = {
            let mut active_agents = self
                .active_agents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active_agents
                .thread_paths
                .remove(&thread_id)
                .and_then(|agent| active_agents.agent_tree.remove(agent.path.as_str()))
                .is_some_and(|metadata| {
                    !metadata.agent_path.as_ref().is_some_and(AgentPath::is_root)
                })
        };
        if removed_counted_agent {
            self.total_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn register_root_thread(&self, thread_id: ThreadId) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root_path = AgentPath::ROOT.to_string();
        if active_agents.metadata_reservations.contains_key(&root_path) {
            return;
        }
        let root_thread_id = active_agents
            .agent_tree
            .entry(root_path.clone())
            .or_insert_with(|| AgentMetadata {
                agent_id: Some(thread_id),
                agent_path: Some(AgentPath::root()),
                agent_nickname: Some(MAIN_AGENT_NICKNAME.to_string()),
                ..Default::default()
            })
            .agent_id;
        if let Some(root_thread_id) = root_thread_id {
            let gate = active_agents.submission_gate(root_thread_id);
            active_agents
                .thread_paths
                .entry(root_thread_id)
                .or_insert_with(|| RegisteredAgent::new(root_path, gate));
        }
    }

    pub(crate) fn agent_id_for_path(&self, agent_path: &AgentPath) -> Option<ThreadId> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .get(agent_path.as_str())
            .and_then(|metadata| metadata.agent_id)
    }

    pub(crate) fn agent_metadata_for_thread(&self, thread_id: ThreadId) -> Option<AgentMetadata> {
        let active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active_agents
            .thread_paths
            .get(&thread_id)
            .and_then(|agent| active_agents.agent_tree.get(&agent.path))
            .cloned()
    }

    pub(crate) fn save_evicted_environments(
        &self,
        thread_id: ThreadId,
        environments: EvictedEnvironments,
        status: AgentStatus,
    ) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(agent) = active_agents.thread_paths.get_mut(&thread_id) {
            agent.evicted_environments = Some(environments);
            agent.evicted_status = Some(status);
        }
    }

    pub(crate) fn evicted_environments(&self, thread_id: ThreadId) -> Option<EvictedEnvironments> {
        let active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active_agents
            .thread_paths
            .get(&thread_id)
            .and_then(|agent| agent.evicted_environments.clone())
    }

    pub(crate) fn is_evicted_instance(&self, thread_id: ThreadId, instance_id: uuid::Uuid) -> bool {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thread_paths
            .get(&thread_id)
            .and_then(|agent| agent.evicted_environments.as_ref())
            .is_some_and(|environments| environments.instance_id == instance_id)
    }

    pub(crate) fn clear_evicted_environments(&self, thread_id: ThreadId) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(agent) = active_agents.thread_paths.get_mut(&thread_id) {
            agent.evicted_environments = None;
            agent.evicted_status = None;
        }
    }

    pub(crate) fn evicted_status(&self, thread_id: ThreadId) -> Option<AgentStatus> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thread_paths
            .get(&thread_id)
            .and_then(|agent| agent.evicted_status.clone())
    }

    pub(crate) fn live_agents(&self) -> Vec<AgentMetadata> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .values()
            .filter(|metadata| {
                metadata.agent_id.is_some()
                    && !metadata.agent_path.as_ref().is_some_and(AgentPath::is_root)
            })
            .cloned()
            .collect()
    }

    pub(crate) fn mailbox_submission(&self, thread_id: ThreadId) -> Arc<AgentSubmission> {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(agent) = active_agents.thread_paths.get(&thread_id) {
            return Arc::clone(&agent.submission);
        }
        Arc::new(AgentSubmission {
            semaphore: active_agents.submission_gate(thread_id),
            registered: false,
        })
    }

    pub(crate) fn submission_is_current(
        &self,
        thread_id: ThreadId,
        submission: &Arc<AgentSubmission>,
    ) -> bool {
        let active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match active_agents.thread_paths.get(&thread_id) {
            Some(agent) => Arc::ptr_eq(&agent.submission, submission),
            None => !submission.registered,
        }
    }

    pub(crate) fn update_last_task_message(
        &self,
        thread_id: ThreadId,
        submission: &Arc<AgentSubmission>,
        last_task_message: Option<String>,
    ) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(agent) = active_agents.thread_paths.get(&thread_id) else {
            return;
        };
        if !Arc::ptr_eq(&agent.submission, submission) {
            return;
        }
        let path = agent.path.clone();
        if let Some(metadata) = active_agents.agent_tree.get_mut(&path) {
            metadata.last_task_message = last_task_message;
        }
    }

    fn register_spawned_thread(&self, agent_metadata: AgentMetadata) {
        let Some(thread_id) = agent_metadata.agent_id else {
            return;
        };
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = agent_metadata
            .agent_path
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("thread:{thread_id}"));
        if let Some(agent_nickname) = agent_metadata.agent_nickname.clone() {
            active_agents.used_agent_nicknames.insert(agent_nickname);
        }
        let gate = active_agents.submission_gate(thread_id);
        if let Some(previous_agent) = active_agents
            .thread_paths
            .insert(thread_id, RegisteredAgent::new(key.clone(), gate))
            && previous_agent.path != key
        {
            active_agents
                .agent_tree
                .remove(previous_agent.path.as_str());
        }
        if let Some(previous_metadata) = active_agents.agent_tree.insert(key, agent_metadata)
            && let Some(previous_thread_id) = previous_metadata.agent_id
            && previous_thread_id != thread_id
        {
            active_agents.thread_paths.remove(&previous_thread_id);
        }
    }

    fn register_spawned_thread_if_absent(&self, agent_metadata: AgentMetadata) -> bool {
        let Some(thread_id) = agent_metadata.agent_id else {
            return false;
        };
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active_agents.thread_paths.contains_key(&thread_id) {
            return false;
        }
        let key = agent_metadata
            .agent_path
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("thread:{thread_id}"));
        if active_agents.metadata_reservations.contains_key(&key)
            || active_agents
                .agent_tree
                .get(&key)
                .is_some_and(|metadata| metadata.agent_id.is_some())
        {
            return false;
        }
        if let Some(agent_nickname) = agent_metadata.agent_nickname.clone() {
            active_agents.used_agent_nicknames.insert(agent_nickname);
        }
        let gate = active_agents.submission_gate(thread_id);
        active_agents
            .thread_paths
            .insert(thread_id, RegisteredAgent::new(key.clone(), gate));
        active_agents.agent_tree.insert(key, agent_metadata);
        true
    }

    fn reserve_agent_nickname(&self, names: &[&str], preferred: Option<&str>) -> Option<String> {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let agent_nickname = if let Some(preferred) = preferred {
            if preferred.eq_ignore_ascii_case(MAIN_AGENT_NICKNAME) {
                return None;
            }
            preferred.to_string()
        } else {
            let names = names
                .iter()
                .copied()
                .filter(|name| !name.eq_ignore_ascii_case(MAIN_AGENT_NICKNAME))
                .collect::<Vec<_>>();
            if names.is_empty() {
                return None;
            }
            loop {
                let available_names: Vec<String> = names
                    .iter()
                    .map(|name| format_agent_nickname(name, active_agents.nickname_reset_count))
                    .filter(|name| {
                        !active_agents.used_agent_nicknames.contains(name)
                            && !active_agents.durable_agent_nicknames.contains(name)
                    })
                    .collect();
                if let Some(name) = available_names.choose(&mut rand::rng()) {
                    break name.clone();
                }
                active_agents.used_agent_nicknames.clear();
                active_agents.nickname_reset_count += 1;
                if let Some(metrics) = codex_otel::global() {
                    let _ = metrics.counter(
                        "codex.multi_agent.nickname_pool_reset",
                        /*inc*/ 1,
                        &[],
                    );
                }
            }
        };
        active_agents
            .used_agent_nicknames
            .insert(agent_nickname.clone());
        Some(agent_nickname)
    }

    pub(crate) fn reserve_durable_agent_nicknames(
        &self,
        nicknames: impl IntoIterator<Item = String>,
    ) {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .durable_agent_nicknames
            .extend(nicknames);
    }

    fn reserve_agent_path(&self, agent_path: &AgentPath) -> Result<()> {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active_agents
            .metadata_reservations
            .contains_key(agent_path.as_str())
        {
            return Err(CodexErr::UnsupportedOperation(format!(
                "agent path `{agent_path}` is reserved for restoration"
            )));
        }
        match active_agents.agent_tree.entry(agent_path.to_string()) {
            Entry::Occupied(_) => Err(CodexErr::UnsupportedOperation(format!(
                "agent path `{agent_path}` already exists"
            ))
            .with_agent_context(AgentErrorContext::DuplicatePath)),
            Entry::Vacant(entry) => {
                entry.insert(AgentMetadata {
                    agent_path: Some(agent_path.clone()),
                    ..Default::default()
                });
                Ok(())
            }
        }
    }

    fn release_reserved_agent_path(&self, agent_path: &AgentPath) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active_agents
            .agent_tree
            .get(agent_path.as_str())
            .is_some_and(|metadata| metadata.agent_id.is_none())
        {
            active_agents.agent_tree.remove(agent_path.as_str());
        }
    }

    fn try_increment_spawned(&self, max_threads: usize) -> bool {
        let mut current = self.total_count.load(Ordering::Acquire);
        loop {
            if current >= max_threads {
                return false;
            }
            match self.total_count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(updated) => current = updated,
            }
        }
    }
}

pub(crate) struct SpawnReservation {
    state: Arc<AgentRegistry>,
    active: bool,
    reserved_agent_nickname: Option<String>,
    reserved_agent_path: Option<AgentPath>,
}

impl SpawnReservation {
    pub(crate) fn reserve_agent_nickname_with_preference(
        &mut self,
        names: &[&str],
        preferred: Option<&str>,
    ) -> Result<String> {
        let agent_nickname = self
            .state
            .reserve_agent_nickname(names, preferred)
            .ok_or_else(|| {
                CodexErr::UnsupportedOperation("no available agent nicknames".to_string())
                    .with_agent_context(AgentErrorContext::NicknameUnavailable)
            })?;
        self.reserved_agent_nickname = Some(agent_nickname.clone());
        Ok(agent_nickname)
    }

    pub(crate) fn reserve_agent_path(&mut self, agent_path: &AgentPath) -> Result<()> {
        self.state.reserve_agent_path(agent_path)?;
        self.reserved_agent_path = Some(agent_path.clone());
        Ok(())
    }

    pub(crate) fn commit(mut self, agent_metadata: AgentMetadata) {
        self.reserved_agent_nickname = None;
        self.reserved_agent_path = None;
        self.state.register_spawned_thread(agent_metadata);
        self.active = false;
    }

    pub(crate) fn commit_if_absent(mut self, agent_metadata: AgentMetadata) -> bool {
        if !self.state.register_spawned_thread_if_absent(agent_metadata) {
            return false;
        }
        self.reserved_agent_nickname = None;
        self.reserved_agent_path = None;
        self.active = false;
        true
    }
}

impl Drop for SpawnReservation {
    fn drop(&mut self) {
        if self.active {
            if let Some(agent_path) = self.reserved_agent_path.take() {
                self.state.release_reserved_agent_path(&agent_path);
            }
            self.state.total_count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;

//! Establish which record may supply ancestry for a path-based legacy resume.

use super::super::ThreadManager;
use super::super::thread_store_rollout_read_error;
use codex_agent_graph_store::AgentGraphStore;
use codex_history::InitialHistory;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::ReadThreadByRolloutPathParams;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::StoredThread;

impl ThreadManager {
    /// Validate an explicitly selected rollout before allowing it to recover missing ownership.
    pub(super) async fn validate_legacy_resume_source(
        &self,
        thread_id: ThreadId,
        history: &InitialHistory,
        graph: &dyn AgentGraphStore,
    ) -> CodexResult<Option<StoredThread>> {
        let InitialHistory::Resumed(resumed) = history else {
            return Ok(None);
        };
        let Some(rollout_path) = resumed.rollout_path.as_ref() else {
            return Ok(None);
        };
        let Some(meta) = resumed.history.iter().rev().find_map(|item| match item {
            RolloutItem::SessionMeta(line) if line.meta.id == thread_id => Some(&line.meta),
            _ => None,
        }) else {
            return Ok(None);
        };
        let alias = self.state.current_agent_alias(thread_id).await?;
        if alias
            .as_ref()
            .is_some_and(|alias| ThreadId::from(alias.session_id) == thread_id)
        {
            return Ok(None);
        }
        match self
            .state
            .read_stored_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
        {
            Ok(_) => {
                if alias.is_none() {
                    let managed = self
                        .state
                        .thread_store
                        .read_session_meta(LoadThreadHistoryParams {
                            thread_id,
                            include_archived: true,
                        })
                        .await
                        .map_err(thread_store_rollout_read_error)?;
                    if managed.session_id != meta.session_id
                        || managed.source.is_non_root_agent() != meta.source.is_non_root_agent()
                        || managed
                            .parent_thread_id
                            .or_else(|| managed.source.parent_thread_id())
                            != meta
                                .parent_thread_id
                                .or_else(|| meta.source.parent_thread_id())
                    {
                        return Err(CodexErr::InvalidRequest(format!(
                            "selected rollout conflicts with managed ownership of {thread_id}"
                        )));
                    }
                }
                return Ok(None);
            }
            Err(error) if matches!(error.details(), CodexErrorDetails::ThreadNotFound(id) if *id == thread_id) =>
                {}
            Err(error) => return Err(error),
        }
        if meta.session_id != thread_id.into()
            || meta.history_mode != ThreadHistoryMode::Legacy
            || !matches!(meta.multi_agent_version, None | Some(MultiAgentVersion::V1))
            || !matches!(
                meta.source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    agent_path: None,
                    ..
                })
            )
        {
            return Ok(None);
        }
        // Inline history cannot supply this proof. Check the on-disk source again
        // before any ownership recovery. A matching existing child alias is allowed
        // to retry if startup previously failed after the graph edge committed.
        let stored = self
            .state
            .thread_store
            .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                rollout_path: rollout_path.clone(),
                include_archived: true,
                include_history: false,
            })
            .await
            .map_err(thread_store_rollout_read_error)?;
        if stored.thread_id != thread_id
            || stored.history_mode != ThreadHistoryMode::Legacy
            || stored.source != meta.source
            || stored.parent_thread_id != meta.parent_thread_id
            || stored
                .parent_thread_id
                .is_some_and(|parent| Some(parent) != stored.source.parent_thread_id())
        {
            return Err(CodexErr::InvalidRequest(format!(
                "legacy resume source changed for {thread_id}"
            )));
        }
        if let Some(parent) = graph
            .find_thread_spawn_parent(thread_id)
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?
            && Some(parent) != stored.source.parent_thread_id()
        {
            return Err(CodexErr::InvalidRequest(format!(
                "legacy resume parent for {thread_id} does not match the assigned parent"
            )));
        }
        Ok(Some(stored))
    }
}

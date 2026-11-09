//! Data model for grouped exec-call history cells in the TUI transcript.
//!
//! An `ExecCell` can represent either a single command or an "exploring" group of related read/
//! list/search commands. The chat widget relies on stable `call_id` matching to route progress and
//! end events into the right cell, and it treats "call id not found" as a real signal (for
//! example, an orphan end that should render as a separate history entry).
//! Transcript-only reasoning stays inside exploration groups so it does not split their
//! compact display, while the expanded transcript retains its position between commands.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use super::command_output_line;
use super::live_output::LiveCommandOutput;
use super::render_cache::RenderCache;
use super::working_directory::CommandDirectory;
use crate::history_cell::ActivityGroup;
use crate::history_cell::HistoryCell;
use codex_app_server_protocol::CommandExecutionSource as ExecCommandSource;
use codex_app_server_protocol::ThreadShellCommandResponseHandling;
use codex_protocol::parse_command::ParsedCommand;
use itertools::Either;

#[derive(Clone, Debug, Default)]
pub(crate) struct CommandOutput {
    pub(crate) exit_code: i32,
    /// The finalized, interleaved stderr and stdout that replaces any streamed preview.
    aggregated_output: String,
    /// The live preview while command-output deltas are still arriving.
    live_output: Option<LiveCommandOutput>,
    /// Final output is immutable; streamed output uses its own incremental counters instead.
    finalized_line_count: OnceLock<usize>,
}

impl CommandOutput {
    pub(crate) fn from_execution(
        status: codex_app_server_protocol::CommandExecutionStatus,
        exit_code: Option<i32>,
        source: ExecCommandSource,
        output: Option<String>,
    ) -> Self {
        let exit_code = if status == codex_app_server_protocol::CommandExecutionStatus::Completed {
            exit_code.unwrap_or_default()
        } else {
            exit_code.filter(|code| *code != 0).unwrap_or(1)
        };
        let output = if source == ExecCommandSource::UnifiedExecInteraction {
            String::new()
        } else {
            output.unwrap_or_default()
        };
        Self::new(exit_code, output)
    }

    pub(crate) fn new(exit_code: i32, aggregated_output: String) -> Self {
        Self {
            exit_code,
            aggregated_output,
            live_output: None,
            finalized_line_count: OnceLock::new(),
        }
    }

    /// Returns the total number of logical lines and the number retained for rendering.
    pub(super) fn line_counts(&self) -> (usize, usize) {
        match self.live_output.as_ref() {
            Some(output) => (output.total_lines(), output.retained_lines()),
            None => {
                let total = *self
                    .finalized_line_count
                    .get_or_init(|| self.aggregated_output.lines().count());
                (total, total)
            }
        }
    }

    /// Returns retained preview lines with reverse traversal for efficient tail rendering.
    pub(super) fn lines(&self) -> impl DoubleEndedIterator<Item = Cow<'_, str>> {
        match self.live_output.as_ref() {
            Some(output) => Either::Left(output.lines()),
            None => Either::Right(self.aggregated_output.lines().map(command_output_line)),
        }
    }

    /// Returns lines for the expanded transcript, including any storage-level omission marker.
    pub(super) fn transcript_lines(&self) -> impl Iterator<Item = Cow<'_, str>> {
        match self.live_output.as_ref() {
            Some(output) => Either::Left(output.transcript_lines()),
            None => Either::Right(self.aggregated_output.lines().map(command_output_line)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ActiveExecCall {
    pub(crate) call_id: String,
    pub(crate) command: Vec<String>,
    pub(crate) parsed: Vec<ParsedCommand>,
    pub(crate) source: ExecCommandSource,
    pub(crate) user_shell_response_handling: Option<ThreadShellCommandResponseHandling>,
    pub(crate) interaction_input: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct ExecCall {
    pub(crate) call_id: String,
    pub(crate) command: Vec<String>,
    pub(crate) parsed: Vec<ParsedCommand>,
    pub(crate) output: Option<CommandOutput>,
    pub(crate) source: ExecCommandSource,
    pub(crate) user_shell_response_handling: Option<ThreadShellCommandResponseHandling>,
    pub(crate) start_time: Option<Instant>,
    pub(crate) duration: Option<Duration>,
    pub(crate) interaction_input: Option<String>,
}

impl From<ActiveExecCall> for ExecCall {
    fn from(call: ActiveExecCall) -> Self {
        Self {
            call_id: call.call_id,
            command: call.command,
            parsed: call.parsed,
            output: None,
            source: call.source,
            user_shell_response_handling: call.user_shell_response_handling,
            start_time: Some(Instant::now()),
            duration: None,
            interaction_input: call.interaction_input,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ExecCell {
    pub(crate) group: ActivityGroup<ExecCall>,
    pub(crate) command_directory: Option<CommandDirectory>,
    // Content/status mutations, including appended details, clear the layout cache.
    pub(super) render_cache: RenderCache,
    animations_enabled: bool,
    output_preview_lines: usize,
    user_shell_output_preview_lines: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputPreviewLineLimits {
    pub(crate) command: usize,
    pub(crate) user_shell: usize,
}

impl Default for OutputPreviewLineLimits {
    fn default() -> Self {
        Self {
            command: codex_config::types::DEFAULT_TUI_COMMAND_OUTPUT_PREVIEW_LINES,
            user_shell: codex_config::types::DEFAULT_TUI_USER_SHELL_OUTPUT_PREVIEW_LINES,
        }
    }
}

impl ExecCell {
    pub(crate) fn new(call: ExecCall, animations_enabled: bool) -> Self {
        Self {
            group: ActivityGroup::new(vec![call]),
            command_directory: None,
            render_cache: RenderCache::default(),
            animations_enabled,
            output_preview_lines: codex_config::types::DEFAULT_TUI_COMMAND_OUTPUT_PREVIEW_LINES,
            user_shell_output_preview_lines:
                codex_config::types::DEFAULT_TUI_USER_SHELL_OUTPUT_PREVIEW_LINES,
        }
    }

    pub(crate) fn with_output_preview_line_limits(
        mut self,
        limits: OutputPreviewLineLimits,
    ) -> Self {
        self.output_preview_lines = limits.command;
        self.user_shell_output_preview_lines = limits.user_shell;
        self.render_cache = RenderCache::default();
        self
    }

    pub(crate) fn add_call(
        &mut self,
        call: ActiveExecCall,
        command_directory: Option<&CommandDirectory>,
    ) -> bool {
        if !self.same_command_directory(command_directory) {
            return false;
        }
        let call = ExecCall::from(call);
        if self.is_exploring_cell() && Self::is_exploring_call(&call) {
            self.render_cache = RenderCache::default();
            self.group.calls.push(call);
            true
        } else {
            false
        }
    }

    /// Historical grouping uses the same compatibility and failure boundary as live calls.
    pub(crate) fn append_completed(&mut self, mut newer: Self) -> Result<(), Box<Self>> {
        if !self.is_exploring_cell()
            || self.should_flush()
            || !newer.is_exploring_cell()
            || !self.same_command_directory(newer.command_directory.as_ref())
        {
            return Err(Box::new(newer));
        }
        newer.group.details.prepend(
            std::mem::take(&mut self.group.details),
            self.group.calls.len(),
        );
        self.group.details = newer.group.details;
        self.group.calls.append(&mut newer.group.calls);
        self.render_cache = RenderCache::default();
        Ok(())
    }

    /// Preserve live clocks and pending output when a validated older page extends exploration.
    pub(crate) fn prepend(&mut self, older: Self) {
        self.command_directory = older.command_directory;
        self.group.prepend(older.group);
        self.render_cache = RenderCache::default();
    }

    /// Retain a new transcript detail after the current calls and invalidate settled layouts.
    pub(crate) fn push_detail(&mut self, detail: Arc<dyn HistoryCell>) {
        self.group.push_detail(detail);
        self.render_cache = RenderCache::default();
    }

    /// Marks the most recently matching call as finished and returns whether a call was found.
    ///
    /// Callers should treat `false` as a routing mismatch rather than silently ignoring it. The
    /// chat widget uses that signal to avoid attaching an orphan `exec_end` event to an unrelated
    /// active exploring cell, which would incorrectly collapse two transcript entries together.
    pub(crate) fn complete_call(
        &mut self,
        call_id: &str,
        output: CommandOutput,
        duration: Duration,
    ) -> bool {
        let Some(call) = self
            .group
            .calls
            .iter_mut()
            .rev()
            .find(|c| c.call_id == call_id)
        else {
            return false;
        };
        call.output = Some(output);
        call.duration = Some(duration);
        call.start_time = None;
        self.render_cache = RenderCache::default();
        true
    }

    pub(crate) fn should_flush(&self) -> bool {
        // Exploration stays open for adjacent calls, including after a failed read/list/search.
        !self.is_exploring_cell() && self.group.calls.iter().all(|c| c.duration.is_some())
    }

    pub(crate) fn mark_failed(&mut self) {
        self.render_cache = RenderCache::default();
        for call in self.group.calls.iter_mut() {
            // Unified exec processes survive turn interruption and report their own exit.
            if call.duration.is_none() && call.source != ExecCommandSource::UnifiedExecStartup {
                let elapsed = call
                    .start_time
                    .map(|st| st.elapsed())
                    .unwrap_or_else(|| Duration::from_millis(0));
                call.start_time = None;
                call.duration = Some(elapsed);
                call.output
                    .get_or_insert_with(CommandOutput::default)
                    .exit_code = 1;
            }
        }
    }

    pub(crate) fn is_exploring_cell(&self) -> bool {
        self.group.calls.iter().all(Self::is_exploring_call)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.group.calls.iter().any(|c| c.duration.is_none())
    }

    pub(crate) fn active_start_time(&self) -> Option<Instant> {
        self.group
            .calls
            .iter()
            .find(|c| c.duration.is_none())
            .and_then(|c| c.start_time)
    }

    pub(crate) fn animations_enabled(&self) -> bool {
        self.animations_enabled
    }

    pub(crate) fn freeze_snapshot(&mut self) {
        self.animations_enabled = false;
        self.render_cache = RenderCache::default();
    }

    pub(super) fn output_preview_lines(&self, source: ExecCommandSource) -> usize {
        if source == ExecCommandSource::UserShell {
            self.user_shell_output_preview_lines
        } else {
            self.output_preview_lines
        }
    }

    pub(crate) fn output_preview_line_limits(&self) -> OutputPreviewLineLimits {
        OutputPreviewLineLimits {
            command: self.output_preview_lines,
            user_shell: self.user_shell_output_preview_lines,
        }
    }

    pub(super) fn is_empty_completed_interaction(&self) -> bool {
        let [call] = self.group.calls.as_slice() else {
            return false;
        };
        call.is_unified_exec_interaction()
            && !self.is_active()
            && call.output.as_ref().is_some_and(|output| {
                output.exit_code == 0 && output.lines().all(|line| line.trim().is_empty())
            })
    }

    pub(crate) fn iter_calls(&self) -> impl Iterator<Item = &ExecCall> {
        self.group.calls.iter()
    }

    pub(crate) fn append_output(&mut self, call_id: &str, chunk: &str) -> bool {
        if chunk.is_empty() {
            return false;
        }
        let Some(call) = self
            .group
            .calls
            .iter_mut()
            .rev()
            .find(|c| c.call_id == call_id)
        else {
            return false;
        };
        let output = call.output.get_or_insert_with(CommandOutput::default);
        output
            .live_output
            .get_or_insert_with(LiveCommandOutput::default)
            .push_str(chunk);
        self.render_cache = RenderCache::default();
        true
    }

    pub(super) fn is_exploring_call(call: &ExecCall) -> bool {
        !matches!(call.source, ExecCommandSource::UserShell)
            && !call.parsed.is_empty()
            && call.parsed.iter().all(|p| {
                matches!(
                    p,
                    ParsedCommand::Read { .. }
                        | ParsedCommand::ListFiles { .. }
                        | ParsedCommand::Search { .. }
                )
            })
    }
}

impl ExecCall {
    pub(crate) fn is_user_shell_command(&self) -> bool {
        matches!(self.source, ExecCommandSource::UserShell)
    }

    pub(crate) fn is_unified_exec_interaction(&self) -> bool {
        matches!(self.source, ExecCommandSource::UnifiedExecInteraction)
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;

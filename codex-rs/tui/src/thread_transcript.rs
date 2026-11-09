//! Project persisted items into the same rich cells as completed live output.
//! Tool grouping spans hidden reasoning but stops at visible content and turn boundaries.
//! Only one computer or exploration group can be pending at a time.

use std::collections::HashMap;
use std::sync::Arc;

use crate::app_server_session::AppServerSession;
use crate::app_server_session::HistoryHydrationScope;
use crate::exec_cell::OutputPreviewLineLimits;
use crate::git_action_directives::parse_assistant_markdown;
use crate::history_cell::AgentMarkdownCell;
use crate::history_cell::DelegatedMessageCell;
use crate::history_cell::HistoryCell;
use crate::history_cell::PlainHistoryCell;
use crate::history_cell::ReasoningSummaryCell;
use crate::history_cell::split_reasoning_summary_parts;
use crate::inline_visualization::InlineVisualizationContext;
use crate::legacy_core::config::Config;
use crate::multi_agents::AgentMetadata;
use crate::multi_agents::AgentPreviewLineLimits;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_protocol::ThreadId;
use ratatui::style::Stylize as _;
use std::path::Path;

mod activity_pages;
mod agent_metadata;
mod computer_groups;
mod exploration_groups;
mod other_items;
pub(crate) mod tools;
mod user_identity;

pub(crate) use activity_pages::fold_trailing_activity_details;
pub(crate) use activity_pages::is_hidden_activity_detail;
pub(crate) use agent_metadata::collab_agent_metadata_from_items;
pub(crate) use agent_metadata::refresh_collab_agent_labels;
#[allow(
    unused_imports,
    reason = "Used by later layers of the TUI refresh stack."
)]
pub(crate) use computer_groups::join_computer_groups;
pub(crate) use computer_groups::older_computer_group;
pub(crate) use exploration_groups::join_exploration_groups;
pub(crate) use exploration_groups::older_exploration_group;
pub(crate) use user_identity::attach_projected_user_identities;

pub(crate) type TranscriptCells = Vec<Arc<dyn HistoryCell>>;

/// Positions within one recovery page. Client IDs also locate optimistic prompts.
#[derive(Debug, Default)]
pub(crate) struct RecoveryOrder {
    pub(crate) prompts: HashMap<String, usize>,
    pub(crate) replies: HashMap<String, usize>,
    pub(crate) ends: HashMap<String, usize>,
    pub(crate) last_end: usize,
    pub(crate) native_notice: std::sync::OnceLock<()>,
}

impl RecoveryOrder {
    pub(crate) fn position(&self, cell: &dyn HistoryCell) -> Option<usize> {
        use crate::history_cell;
        let row = cell.as_any();
        if let Some(user) = row.downcast_ref::<history_cell::UserHistoryCell>() {
            self.prompts.get(user.cloud_prompt_id()?)
        } else if let Some(reply) = row.downcast_ref::<AgentMarkdownCell>() {
            let id = reply
                .completed_item_id
                .as_ref()
                .or_else(|| reply.interrupted_item.as_ref().map(|(_, id)| id))?;
            self.replies.get(id)
        } else if let Some(pending) = row.downcast_ref::<history_cell::PendingAgentMessageCell>() {
            self.replies.get(&pending.0.1)
        } else if let Some(end) = row.downcast_ref::<history_cell::FinalMessageSeparator>() {
            self.ends.get(end.turn_id.as_ref()?)
        } else {
            self.ends.get(
                row.downcast_ref::<history_cell::InterruptionNotice>()?
                    .0
                    .as_ref()?,
            )
        }
        .copied()
    }
}

enum PendingActivity {
    Computer(crate::history_cell::ComputerActivityCell),
    Exploration(Box<crate::exec_cell::ExecCell>),
}

impl PendingActivity {
    fn flush(pending: &mut Option<Self>, cells: &mut TranscriptCells) {
        let cell: Arc<dyn HistoryCell> = match pending.take() {
            Some(Self::Computer(group)) => Arc::new(group),
            Some(Self::Exploration(group)) => Arc::<crate::exec_cell::ExecCell>::from(group),
            None => return,
        };
        cells.push(cell);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RawReasoningVisibility {
    Hidden,
    Visible,
}

/// Captured view settings shared by grouped and standalone item projection.
#[derive(Clone)]
struct ItemProjectionContext<'a> {
    viewed_thread: Option<ThreadId>,
    cwd: &'a Path,
    raw_reasoning_visibility: RawReasoningVisibility,
    inline_visualization_context: Option<InlineVisualizationContext>,
    show_compact_summary: bool,
    output_preview_line_limits: OutputPreviewLineLimits,
    agent_preview_line_limits: AgentPreviewLineLimits,
    metadata: &'a HashMap<ThreadId, AgentMetadata>,
}

pub(crate) async fn load_session_transcript(
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
    raw_reasoning_visibility: RawReasoningVisibility,
    config: Option<&Config>,
) -> std::io::Result<TranscriptCells> {
    let mut thread = app_server
        .thread_read(thread_id, /*include_turns*/ false)
        .await
        .map_err(std::io::Error::other)?;
    app_server
        .hydrate_initial_thread_history(
            &mut thread,
            /*turn_cursor*/ None,
            /*item_cursor*/ None,
            /*config*/ None,
            /*local_settings*/ None,
            HistoryHydrationScope::FullTranscript,
        )
        .await
        .map_err(std::io::Error::other)?;
    Ok(thread_to_transcript_cells(
        thread,
        raw_reasoning_visibility,
        config,
    ))
}

pub(crate) fn thread_to_transcript_cells(
    thread: Thread,
    raw_reasoning_visibility: RawReasoningVisibility,
    config: Option<&Config>,
) -> TranscriptCells {
    let metadata =
        collab_agent_metadata_from_items(thread.turns.iter().flat_map(Turn::item_payloads));
    let cwd = thread.cwd;
    let thread_id = ThreadId::from_string(&thread.id).ok();
    let mut cells = thread
        .turns
        .into_iter()
        .flat_map(|turn| {
            let mut cells = thread_items_to_transcript_cells(
                thread_id,
                cwd.as_path(),
                turn.item_payloads().cloned(),
                raw_reasoning_visibility,
                config,
            );
            attach_projected_user_identities(
                &cells,
                turn.item_payloads()
                    .map(|item| (Some(turn.id.as_str()), item)),
            );
            if let Some(error) = turn.error {
                cells.push(Arc::new(crate::history_cell::new_error_event(
                    error.message,
                )));
            }
            cells
        })
        .collect::<TranscriptCells>();
    refresh_collab_agent_labels(&mut cells, &metadata);
    if cells.is_empty() {
        cells.push(Arc::new(PlainHistoryCell::new(vec![
            "No transcript content available".italic().dim().into(),
        ])));
    }
    cells
}

pub(crate) fn thread_items_to_transcript_cells(
    thread_id: Option<ThreadId>,
    cwd: &Path,
    items: impl IntoIterator<Item = ThreadItemPayload>,
    raw_reasoning_visibility: RawReasoningVisibility,
    config: Option<&Config>,
) -> TranscriptCells {
    let output_preview_line_limits =
        config.map_or_else(OutputPreviewLineLimits::default, |config| {
            OutputPreviewLineLimits {
                command: config.tui_command_output_preview_lines,
                user_shell: config.tui_user_shell_output_preview_lines,
            }
        });
    thread_items_to_transcript_cells_with_preview_line_limits(
        thread_id,
        cwd,
        items,
        raw_reasoning_visibility,
        config,
        output_preview_line_limits,
        config.map_or_else(AgentPreviewLineLimits::default, |config| {
            AgentPreviewLineLimits {
                prompt: config.tui_agent_prompt_preview_lines,
                response: config.tui_agent_response_preview_lines,
            }
        }),
    )
}

pub(crate) fn thread_items_to_transcript_cells_with_preview_line_limits(
    thread_id: Option<ThreadId>,
    cwd: &Path,
    items: impl IntoIterator<Item = ThreadItemPayload>,
    raw_reasoning_visibility: RawReasoningVisibility,
    config: Option<&Config>,
    output_preview_line_limits: OutputPreviewLineLimits,
    agent_preview_line_limits: AgentPreviewLineLimits,
) -> TranscriptCells {
    let items = items.into_iter().collect::<Vec<_>>();
    let metadata = collab_agent_metadata_from_items(&items);
    let inline_visualization_context = config.and_then(|config| {
        thread_id.and_then(|thread_id| InlineVisualizationContext::from_config(config, thread_id))
    });
    let show_compact_summary = config.is_none_or(|config| config.show_compact_summary);
    let projection = ItemProjectionContext {
        viewed_thread: thread_id,
        cwd,
        raw_reasoning_visibility,
        inline_visualization_context,
        show_compact_summary,
        output_preview_line_limits,
        agent_preview_line_limits,
        metadata: &metadata,
    };
    let mut cells: TranscriptCells = Vec::new();
    let mut pending = None;
    let mut previous_command_cwd = None;
    let base_directory = codex_utils_path_uri::PathUri::from_host_native_path(cwd).ok();
    for item in items {
        if matches!(item, ThreadItemPayload::Reasoning { .. })
            && let Some(group) = &mut pending
        {
            for cell in item_to_cells(item, projection.clone()) {
                match group {
                    PendingActivity::Computer(group) => group.group.push_detail(cell),
                    PendingActivity::Exploration(group) => group.push_detail(cell),
                }
            }
            continue;
        }
        let command_directory = match &item {
            ThreadItemPayload::CommandExecution {
                cwd: command_cwd,
                source,
                ..
            } if *source
                != codex_app_server_protocol::CommandExecutionSource::UnifiedExecInteraction
                && !command_cwd.as_str().is_empty() =>
            {
                let directory = base_directory
                    .clone()
                    .or_else(|| command_cwd.to_inferred_path_uri())
                    .map(|base| {
                        crate::exec_cell::CommandDirectory::new(
                            command_cwd.clone(),
                            base,
                            previous_command_cwd.as_ref(),
                        )
                    });
                previous_command_cwd = Some(command_cwd.clone());
                directory
            }
            _ => None,
        };
        if let Some(cell) = tools::historical_tool_fallback(&item) {
            PendingActivity::flush(&mut pending, &mut cells);
            if let Some(directory) = command_directory {
                cells.push(Arc::new(crate::exec_cell::CommandDirectoryHistoryCell {
                    inner: cell,
                    directory,
                }));
            } else {
                cells.push(Arc::new(cell));
            }
            continue;
        }
        match item {
            item @ ThreadItemPayload::McpToolCall { .. } => {
                let Some(call) = tools::McpHistory::from_item(item) else {
                    PendingActivity::flush(&mut pending, &mut cells);
                    continue;
                };
                if call.invocation.is_computer_activity() {
                    match &mut pending {
                        Some(PendingActivity::Computer(group)) => {
                            computer_groups::append(group, call);
                        }
                        Some(PendingActivity::Exploration(_)) | None => {
                            PendingActivity::flush(&mut pending, &mut cells);
                            let mut group = crate::history_cell::ComputerActivityCell::default();
                            computer_groups::append(&mut group, call);
                            pending = Some(PendingActivity::Computer(group));
                        }
                    }
                } else {
                    PendingActivity::flush(&mut pending, &mut cells);
                    let cell = call.into_cell();
                    cells.push(Arc::new(cell));
                }
            }
            item @ ThreadItemPayload::CommandExecution { .. } => {
                if matches!(pending, Some(PendingActivity::Computer(_))) {
                    PendingActivity::flush(&mut pending, &mut cells);
                }
                if let Some(command) = tools::CommandHistory::from_item(item) {
                    let newer = command
                        .into_cell(output_preview_line_limits)
                        .with_command_directory(command_directory);
                    if let Some(PendingActivity::Exploration(group)) = &mut pending {
                        if let Err(newer) = group.append_completed(newer) {
                            PendingActivity::flush(&mut pending, &mut cells);
                            pending = Some(PendingActivity::Exploration(newer));
                        }
                    } else {
                        pending = Some(PendingActivity::Exploration(Box::new(newer)));
                    }
                    if let Some(PendingActivity::Exploration(group)) = &pending
                        && group.should_flush()
                    {
                        PendingActivity::flush(&mut pending, &mut cells);
                    }
                }
            }
            item => {
                let projected = item_to_cells(item, projection.clone());
                if !projected.is_empty() {
                    PendingActivity::flush(&mut pending, &mut cells);
                    cells.extend(projected);
                }
            }
        }
    }
    PendingActivity::flush(&mut pending, &mut cells);
    refresh_collab_agent_labels(&mut cells, &metadata);
    cells
}

/// Project one item without changing the active widget or its turn lifecycle.
fn item_to_cells(item: ThreadItemPayload, context: ItemProjectionContext<'_>) -> TranscriptCells {
    let ItemProjectionContext {
        viewed_thread,
        cwd,
        raw_reasoning_visibility,
        inline_visualization_context,
        show_compact_summary,
        output_preview_line_limits,
        agent_preview_line_limits,
        metadata,
    } = context;
    let mut cells: TranscriptCells = Vec::new();
    match item {
        ThreadItemPayload::UserMessage {
            id,
            client_id,
            content,
        } => {
            let display = crate::chatwidget::ChatWidget::user_message_display_from_inputs(&content);
            let mut cell = crate::history_cell::new_user_prompt(
                display.message,
                display.text_elements,
                display.local_images,
                display.remote_image_urls,
            )
            .with_async_replies(display.replies, cwd)
            .with_cloud_prompt_id(Some(client_id.clone().unwrap_or(id)));
            cell.client_id = client_id;
            cells.push(Arc::new(cell));
        }
        ThreadItemPayload::AgentMessage {
            id,
            attribution: Some(attribution),
            input,
            text,
            phase,
            ..
        } => {
            if let Some(cell) =
                crate::multi_agents::background_completion_history_cell_from_agent_message(
                    &id,
                    &text,
                    phase.as_ref(),
                    Some(&attribution),
                    agent_preview_line_limits.response,
                    |_| crate::multi_agents::AgentMetadata::default(),
                )
            {
                cells.push(Arc::new(cell));
                return cells;
            }
            cells.push(Arc::new(
                crate::history_cell::AgentInputHistoryCell::new(
                    attribution,
                    input.unwrap_or_default(),
                    text,
                    viewed_thread,
                )
                .with_receipt_id(&id)
                .with_response_preview_lines(agent_preview_line_limits.response),
            ));
        }
        ThreadItemPayload::AgentMessage {
            id,
            text,
            phase,
            inter_agent_source: Some(_),
            ..
        } => {
            if let Some(cell) =
                crate::multi_agents::background_commentary_history_cell_from_agent_message(
                    &id,
                    &text,
                    phase.as_ref(),
                    agent_preview_line_limits.response,
                    |_| crate::multi_agents::AgentMetadata::default(),
                )
            {
                cells.push(Arc::new(cell));
                return cells;
            }
            cells.push(Arc::new(
                AgentMarkdownCell::new_with_inline_visualizations_and_phase(
                    text,
                    cwd,
                    inline_visualization_context,
                    phase,
                ),
            ));
        }
        ThreadItemPayload::AgentMessage {
            id,
            text,
            phase,
            questions,
            ..
        } => {
            let cell = crate::multi_agents::background_completion_history_cell_from_agent_message(
                &id,
                &text,
                phase.as_ref(),
                /*attribution*/ None,
                agent_preview_line_limits.response,
                |_| crate::multi_agents::AgentMetadata::default(),
            )
            .or_else(|| {
                crate::multi_agents::background_commentary_history_cell_from_agent_message(
                    &id,
                    &text,
                    phase.as_ref(),
                    agent_preview_line_limits.response,
                    |_| crate::multi_agents::AgentMetadata::default(),
                )
            });
            if let Some(cell) = cell {
                cells.push(Arc::new(cell));
                return cells;
            }
            let parsed = parse_assistant_markdown(&text, cwd);
            if !parsed.visible_markdown.trim().is_empty() {
                cells.push(Arc::new(
                    AgentMarkdownCell::new_with_inline_visualizations_and_phase(
                        parsed.visible_markdown,
                        cwd,
                        inline_visualization_context,
                        phase,
                    )
                    .with_completed_item(Some(id))
                    .with_questions(questions.as_deref().unwrap_or_default()),
                ));
            }
        }
        ThreadItemPayload::FunctionCallOutput {
            name,
            namespace,
            output,
            ..
        } => {
            if let Some((source_thread_id, prompt)) =
                crate::dynamic_tools::parse_delegated_tool_output(
                    &name,
                    namespace.as_deref(),
                    &output,
                )
            {
                cells.push(Arc::new(DelegatedMessageCell::new(
                    &source_thread_id,
                    prompt,
                )));
            }
        }
        ThreadItemPayload::Plan { text, .. } => {
            if !text.trim().is_empty() {
                cells.push(Arc::new(crate::history_cell::new_proposed_plan(text, cwd)));
            }
        }
        ThreadItemPayload::Reasoning {
            id,
            summary,
            content,
        } => {
            let (header, mut text) = split_reasoning_summary_parts(&summary);
            if matches!(raw_reasoning_visibility, RawReasoningVisibility::Visible)
                && !content.is_empty()
            {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&content.join("\n\n"));
            }
            if !text.trim().is_empty() {
                let mut cell =
                    ReasoningSummaryCell::new(header, text, cwd, /*transcript_only*/ true);
                cell.set_source_item_id(id);
                cells.push(Arc::new(cell));
            }
        }
        item @ ThreadItemPayload::CommandExecution { .. } => {
            if let Some(command) = tools::CommandHistory::from_item(item) {
                cells.push(Arc::new(command.into_cell(output_preview_line_limits)));
            }
        }
        ThreadItemPayload::MailboxRead(item) => cells.push(Arc::new(
            crate::multi_agents::history_cell_for_mailbox_read(&item, |thread_id| {
                metadata.get(&thread_id).cloned().unwrap_or_default()
            }),
        )),
        ThreadItemPayload::Sleep(item) => {
            cells.push(Arc::new(crate::history_cell::new_compact_sleep_cell(item)))
        }
        other => cells.extend(other_items::cells(
            other,
            cwd,
            show_compact_summary,
            agent_preview_line_limits,
            metadata,
        )),
    }
    cells
}

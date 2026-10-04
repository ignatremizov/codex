//! Captures synchronous evidence once for the common preparation pass.
//! Image admission waits for final input selection after pre-turn compaction.

use codex_guardian_context::ElasticSection;
use codex_guardian_reviewer::GuardianPromptItems;
use codex_protocol::models::ResponseItem;

use super::super::prompt::GuardianPromptMode;
use super::super::prompt::GuardianTranscriptHistory;
use super::super::prompt::collect_guardian_prompt_items_with_parent_turn;
use super::GuardianReviewSessionParams;

pub(super) async fn build_guardian_prompt_items(
    params: &GuardianReviewSessionParams,
    reviewer_history: &[codex_history::ResponseItemEnvelope],
    history: GuardianTranscriptHistory<'_>,
    mode: GuardianPromptMode,
    reviewed_node_repl_evidence_sequence: u64,
) -> anyhow::Result<GuardianPromptItems> {
    let selected_tool_names = params
        .spawn_config
        .guardian_sync_elastic_budget
        .as_ref()
        .filter(|budget| {
            budget
                .sections
                .contains_key(&ElasticSection::TranscriptSelectedExecResults)
        })
        .map_or(&[][..], |budget| budget.selected_exec_tool_names.as_slice());
    let select_exec_output = |output: &ResponseItem| {
        params
            .parent_session
            .services
            .executed_tool_calls
            .exec_output_matches(output, selected_tool_names)
    };
    let mut collected = collect_guardian_prompt_items_with_parent_turn(
        params.parent_session.as_ref(),
        history,
        Some(&params.parent_context),
        params.reasons.clone(),
        params.request.clone(),
        (!selected_tool_names.is_empty()).then_some(&select_exec_output),
        reviewed_node_repl_evidence_sequence,
    )
    .await?;
    collected.profile.transcript_format = params.spawn_config.guardian_transcript_mode;
    // Keep screenshot candidates until final input selection sees the surviving history.
    codex_guardian_reviewer::compose_guardian_prompt_for_pending_input(
        collected.sections,
        &collected.profile,
        mode,
        collected.history_version,
        &collected.session_id,
        collected.node_repl_evidence_sequence,
        codex_guardian_reviewer::DeferredPromptPreparation {
            budgeting: params.spawn_config.guardian_context_budgeting(),
            reviewer_history,
        },
    )
}

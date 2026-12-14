//! Canonical checkpoint publication, separate from model-context selection.

use super::*;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::AdditionalContextState;
use crate::context::world_state::PreviousSectionState;
use crate::context::world_state::WorldStateSection;
use crate::context_manager::updates::merge_world_state_updates;
use codex_extension_api::RestoredSkillsInventory;

#[cfg(test)]
#[path = "user_agent_checkpoint_tests.rs"]
mod tests;

impl PublishedCompaction {
    /// Evidence for reconciliation ends at the published checkpoint, not at live suffix
    /// items or pending mail that may follow the checkpoint inside the accepted prefix.
    pub(crate) fn checkpoint_context(&self) -> Option<(&[ResponseItemEnvelope], &ResponseItem)> {
        let accepted = &self.history[..self.compacted_prefix_len];
        let index = accepted.iter().rposition(|entry| {
            matches!(
                entry.item,
                ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
            )
        })?;
        Some((&accepted[..index], &accepted[index].item))
    }
}

impl Session {
    pub(crate) async fn publish_compacted_history<'a>(
        &self,
        mut items: Vec<ResponseItemEnvelope>,
        reference_context_item: TurnContextItem,
        mut world_state_baseline: WorldStateSnapshot,
        rejected_audio_file_ids: std::collections::BTreeSet<String>,
        installation: CompactedHistoryInstallation<'a>,
    ) -> CodexResult<Option<PublishedCompaction>> {
        let audio_only = matches!(
            &installation,
            CompactedHistoryInstallation::AudioBudget { .. }
        );
        // Goal-first ordering: never acquire a contributor lease while holding publication.
        let mut contributions = Vec::new();
        if !audio_only {
            for contributor in self.services.extensions.context_contributors() {
                contributions.push(
                    contributor
                        .contribute_post_compaction_context(
                            &self.services.session_extension_data,
                            &self.services.thread_extension_data,
                        )
                        .await,
                );
            }
        }
        let _observation = self
            .services
            .local_agent_runtime
            .control(self.session_id())
            .acquire_response_observation_transaction(self.presentation_id())
            .await;
        let permit = thread_settings::acquire_persistence_lock(self).await;
        self.check_history_publication()?;
        let observation_clock_floor_ms = match &self.realtime_history {
            Some(history) => history.lock().await.observation_clock.floor_ms(),
            None => None,
        };
        let (
            compacted_item,
            metadata,
            started_item,
            advance_window,
            trace,
            compacted_prefix_len,
            observation_artifacts,
            activity_cutoff,
        ) = {
            let mut state = self.state.lock().await;
            let mut audio_prefix_len = None;
            let (replacement, advance_window, trace, activity_cutoff) = match installation {
                CompactedHistoryInstallation::AudioBudget {
                    snapshot,
                    compacted_prefix_len,
                    turn_context,
                    started_item,
                } => {
                    if !state.history.same_audio_input(snapshot) {
                        return Ok(None);
                    }
                    audio_prefix_len = Some(compacted_prefix_len);
                    let (window_number, window_ids) = state.prepare_auto_compact_window();
                    (
                        CompactedHistoryReplacement {
                            items,
                            unsummarized_suffix: Vec::new(),
                            world_state_baseline,
                            metadata: CompactedHistoryMetadata {
                                input_goal_ids: Default::default(),
                                completion_source_items: Vec::new(),
                                message: String::new(),
                                compaction_summary_tokens: None,
                                window_number,
                                window_ids,
                                compaction_response_id: None,
                                compaction_model_hash: None,
                                reviewer_compaction_hash: None,
                            },
                            started_item: Some((turn_context, started_item)),
                        },
                        true,
                        None,
                        None,
                    )
                }
                CompactedHistoryInstallation::Complete(metadata, trace, activity_cutoff) => {
                    let mut world_state_baseline = world_state_baseline;
                    if let Some(previous) = state.history.world_state_baseline() {
                        world_state_baseline.retain_input_context(previous);
                    }
                    let context = ActiveInputContext::from_history(&state.history)
                        .restore_for_checkpoint(state.history.annotated_items(), &items);
                    if !context.is_empty() {
                        items = compact::insert_initial_context_before_last_real_user_or_summary(
                            items, context,
                        );
                    }
                    (
                        CompactedHistoryReplacement {
                            items,
                            unsummarized_suffix: Vec::new(),
                            world_state_baseline,
                            metadata,
                            started_item: None,
                        },
                        false,
                        trace,
                        activity_cutoff,
                    )
                }
                CompactedHistoryInstallation::Prefix(prefix, activity_cutoff) => {
                    let Some(replacement) = prefix.assemble_replacement(
                        &state,
                        items,
                        world_state_baseline,
                        self.services.model_client.auth_owner(),
                    ) else {
                        return Ok(None);
                    };
                    (replacement, true, None, activity_cutoff)
                }
            };
            let CompactedHistoryReplacement {
                items: replacement_items,
                mut unsummarized_suffix,
                world_state_baseline: baseline,
                metadata,
                started_item,
            } = replacement;
            items = replacement_items;
            world_state_baseline = baseline;
            // A complete replacement keeps goal edits accepted after its input.
            // A prepared prefix already contains current edits in its unchanged suffix.
            if !advance_window {
                let replacement_goal_ids = crate::context::UserGoalUpdate::message_ids(
                    items.iter().map(|envelope| &envelope.item),
                );
                items.extend(
                    state
                        .history
                        .annotated_items()
                        .iter()
                        .filter(|envelope| {
                            crate::context::UserGoalUpdate::message_text(&envelope.item).is_some()
                                && envelope.item.id().is_some_and(|id| {
                                    !metadata.input_goal_ids.contains(id)
                                        && !replacement_goal_ids.contains(id)
                                })
                        })
                        .cloned(),
                );
            }
            let task_contexts = self
                .response_observation_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .task_contexts
                .values()
                .cloned()
                .collect::<Vec<_>>();
            if audio_only {
                // Audio rewrites only remove planned clips from the current input.
                state.history.checkpoint_sampling(&mut items);
            } else {
                let source = state.history.annotated_items();
                // Only canonical history may carry this historical audit context forward.
                let mut reply_routes = compact::persistent_agent_reply_routes(source);
                items.retain(|item| {
                    codex_history::persistent_agent_reply_route_source(item).is_none()
                });
                unsummarized_suffix.retain(|item| {
                    if codex_history::persistent_agent_reply_route_source(item).is_none() {
                        return true;
                    }
                    if let Some(position) = reply_routes.iter().position(|route| route == item) {
                        reply_routes.remove(position);
                        return true;
                    }
                    false
                });
                let source_mcp = source
                    .iter()
                    .filter(|envelope| {
                        crate::context::McpServerUseInstructions::matches_response_item(
                            &envelope.item,
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                // The accepted source is authoritative, including equal text at distinct positions.
                // Retain any genuinely new replacement envelope as well, never deduplicate the source.
                let mut retained = source_mcp.clone();
                retained.extend(reply_routes);
                items.retain(|envelope| {
                    if !crate::context::McpServerUseInstructions::matches_response_item(
                        &envelope.item,
                    ) {
                        return true;
                    }
                    if !source_mcp.contains(envelope) {
                        retained.push(envelope.clone());
                    }
                    false
                });
                let inventory = source
                    .iter()
                    .rev()
                    .find_map(RestoredSkillsInventory::from_envelope)
                    .or_else(|| {
                        items
                            .iter()
                            .rev()
                            .find_map(RestoredSkillsInventory::from_envelope)
                    });
                items.retain(|envelope| RestoredSkillsInventory::from_envelope(envelope).is_none());
                unsummarized_suffix.retain(|envelope| {
                    !crate::context::McpServerUseInstructions::matches_response_item(&envelope.item)
                        && RestoredSkillsInventory::from_envelope(envelope).is_none()
                });
                let fresh = items.iter_mut().filter(|entry| {
                    entry
                        .metadata
                        .as_ref()
                        .and_then(|m| m.history_sequence)
                        .is_none()
                });
                self.context_ids
                    .assign_prefix_ids(fresh.map(|entry| &mut entry.item));
                // Only newly constructed replacement items need identity. Accepted source
                // envelopes must survive byte-for-byte, including legacy absent IDs.
                for envelope in &mut items {
                    self.assign_missing_response_item_id(&mut envelope.item);
                }
                if let Some(inventory) = inventory {
                    retained.push(inventory.envelope().clone());
                }
                let mut contribution_context = None;
                for contribution in &mut contributions {
                    let context = contribution.take_additional_context();
                    for entry in context.values() {
                        entry
                            .validate()
                            .map_err(|message| CodexErr::InvalidRequest(message.into()))?;
                    }
                    // Deduplicate contributions against this checkpoint's earlier contributions
                    // while leaving the active client context baseline intact.
                    let section = AdditionalContextState::new(
                        &context,
                        self.enabled(Feature::UntrustedAsToolOutput),
                        &self.services.session_telemetry,
                        &self.context_ids,
                    )
                    .extending();
                    let previous = contribution_context
                        .as_ref()
                        .map_or(PreviousSectionState::Absent, PreviousSectionState::Known);
                    let (snapshot, updates) = section.render_diff(previous);
                    contribution_context = snapshot;
                    retained.extend(merge_world_state_updates(updates).into_iter().map(|item| {
                        let mut envelope = ResponseItemEnvelope::new(item);
                        if matches!(envelope.item, ResponseItem::FunctionCallOutput { .. }) {
                            envelope
                                .metadata
                                .get_or_insert_default()
                                .additional_context_tool_output = true;
                        }
                        envelope
                    }));
                    retained.extend(contribution.take_items().into_iter().map(|mut item| {
                        self.assign_missing_response_item_id(&mut item);
                        ResponseItemEnvelope::new(item)
                    }));
                }
                // Only an acknowledged payload seen by this exact request may be summarized.
                for completion in &state.acknowledged_completion_contexts {
                    if !completion.pending
                        && metadata
                            .completion_source_items
                            .contains(&completion.item.item)
                    {
                        continue;
                    }
                    items.retain(|item| item != &completion.item);
                    if completion.pending {
                        unsummarized_suffix.retain(|item| item != &completion.item);
                    } else if !unsummarized_suffix.contains(&completion.item) {
                        retained.push(completion.item.clone());
                    }
                }
                let trusted_tasks = task_contexts
                    .iter()
                    .filter_map(|task| task.item.id().map(|id| (id.clone(), task.item.clone())))
                    .collect();
                // Model replacements and extension contributions are not canonical task authority.
                // Preserve reserved identity only for the exact acknowledged envelope.
                completion_replay::normalize_unproven_tasks(&mut items, &trusted_tasks);
                completion_replay::normalize_unproven_tasks(&mut retained, &trusted_tasks);
                for task in &task_contexts {
                    if source.contains(&task.item)
                        && !metadata.completion_source_items.contains(&task.item.item)
                    {
                        items.retain(|item| item != &task.item);
                        if !unsummarized_suffix.contains(&task.item) {
                            retained.push(task.item.clone());
                        }
                    }
                }
                let retained_from_source = retained
                    .iter()
                    .map(|envelope| {
                        source.contains(envelope)
                            || state
                                .acknowledged_completion_contexts
                                .iter()
                                .any(|completion| &completion.item == envelope)
                    })
                    .collect::<Vec<_>>();
                let boundary = items
                    .iter()
                    .position(|envelope| {
                        matches!(
                            &envelope.item,
                            ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                        ) || matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "user")
                    })
                    .unwrap_or(items.len());
                // Checkpoint sampling on replacement-owned records. Original
                // inventories retain their complete metadata, including older sampling watermarks.
                for replacement in items
                    .split_mut(|item| item.id().and_then(|id| trusted_tasks.get(id)) == Some(item))
                {
                    state.history.checkpoint_sampling(replacement);
                }
                for (envelope, from_source) in retained.iter_mut().zip(retained_from_source) {
                    if !from_source {
                        state
                            .history
                            .checkpoint_sampling(std::slice::from_mut(envelope));
                    }
                }
                items.splice(boundary..boundary, retained);
            }
            // An audio-only rewrite retains the previous media boundary. A
            // semantic checkpoint certifies its new prefix before adding the live suffix.
            let prefix_len = audio_prefix_len.unwrap_or(items.len());
            crate::context::sanitize_compacted_media_envelopes(&mut items, prefix_len);
            if let Some(compaction_model_hash) = &metadata.compaction_model_hash
                && let Some(checkpoint) = items.iter_mut().rev().find(|envelope| {
                    matches!(
                        envelope.item,
                        ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                    )
                })
            {
                checkpoint
                    .metadata
                    .get_or_insert_default()
                    .compaction_model_hash = Some(compaction_model_hash.clone());
            }
            items.extend(unsummarized_suffix.iter().cloned());
            let mut canonical_items = items.clone();
            canonical_items.splice(
                prefix_len..prefix_len,
                state
                    .acknowledged_completion_contexts
                    .iter()
                    .filter(|completion| completion.pending)
                    .map(|completion| completion.item.clone()),
            );
            let canonical_has_pending = canonical_items.len() != items.len();
            let canonical_prefix_len = prefix_len + canonical_items.len() - items.len();
            crate::context::sanitize_compacted_media_envelopes(
                &mut canonical_items,
                canonical_prefix_len,
            );
            let observations = self
                .services
                .local_agent_runtime
                .control(self.session_id())
                .response_observation_snapshots_for_parent(self.presentation_id());
            let mut observation_artifacts = Vec::new();
            for task in task_contexts {
                if canonical_items.contains(&task.item) {
                    observation_artifacts.push(RolloutItem::InterAgentCommunicationMetadata {
                        trigger_turn: false,
                    });
                    observation_artifacts.push(RolloutItem::ResponseItem(task.item));
                    observation_artifacts
                        .push(RolloutItem::AgentResponseObservation(task.observation));
                }
            }
            for completion in &state.acknowledged_completion_contexts {
                let Some(id) = completion.item.id() else {
                    continue;
                };
                if !canonical_items.contains(&completion.item) {
                    continue;
                }
                let committed = observations
                    .iter()
                    .filter(|observation| {
                        observation
                            .committed_delivery_response_item_ids
                            .contains(id)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !committed.is_empty() {
                    observation_artifacts.push(RolloutItem::InterAgentCommunicationMetadata {
                        trigger_turn: false,
                    });
                    observation_artifacts.push(RolloutItem::ResponseItem(completion.item.clone()));
                    observation_artifacts.extend(
                        committed
                            .into_iter()
                            .map(RolloutItem::AgentResponseObservation),
                    );
                }
            }
            observation_artifacts.extend(
                observations
                    .into_iter()
                    .map(RolloutItem::AgentResponseObservation),
            );
            let mut projected = state.history.clone();
            projected.extend_rejected_audio_file_ids(rejected_audio_file_ids.clone());
            projected.replace_compacted(
                canonical_items.clone(),
                metadata.reviewer_compaction_hash.as_deref(),
            );
            let compacted_item = CompactedItem {
                message: metadata.message.clone(),
                replacement_history: Some(canonical_items),
                retained_context: Some(projected.retained_context().clone()),
                guardian_history: if state.session_configuration.trusted_guardian_reviewer {
                    None
                } else {
                    projected.compacted_guardian_history_checkpoint(&items[prefix_len..])
                },
                mcp_resource_origins: self.services.mcp_runtime.resource_origin_checkpoint(),
                compaction_summary_tokens: metadata.compaction_summary_tokens,
                window_number: Some(metadata.window_number),
                first_window_id: Some(metadata.window_ids.first_window_id.clone()),
                previous_window_id: metadata.window_ids.previous_window_id.clone(),
                window_id: Some(metadata.window_ids.window_id.clone()),
                compaction_response_id: metadata.compaction_response_id.clone(),
                latest_token_usage_record: if canonical_has_pending {
                    None
                } else {
                    state.latest_token_usage_record.clone().map(Box::new)
                },
                resume_metadata: Some(CompactionResumeMetadata {
                    rejected_audio_file_ids: projected.rejected_audio_file_ids(),
                    observation_clock_floor_ms,
                    ..self.compaction_resume_metadata(&state)
                }),
                replacement_history_media_sanitized_prefix_len: Some(
                    u64::try_from(canonical_prefix_len).unwrap_or(u64::MAX),
                ),
                replacement_history_media_repair: false,
            };
            (
                compacted_item,
                metadata,
                started_item,
                advance_window,
                trace,
                prefix_len,
                observation_artifacts,
                activity_cutoff,
            )
        };
        if let Some((turn_context, item)) = started_item {
            // Reject stale candidates before announcing installation or touching storage.
            self.emit_turn_item_started(turn_context, item).await;
        }
        let mut rollout_items = vec![RolloutItem::Compacted(Box::new(compacted_item))];
        rollout_items.push(RolloutItem::WorldState(WorldStateItem::full(
            world_state_baseline.clone().into_object(),
        )));
        rollout_items.push(RolloutItem::TurnContext(reference_context_item.clone()));
        rollout_items.push(RolloutItem::EventMsg(
            thread_settings::applied_event(self).await,
        ));
        rollout_items.extend(observation_artifacts);
        let activity = self.compaction_activity.clone();
        let receiver = self.dispatch_history_publication(
            permit,
            rollout_items,
            contributions,
            /*acknowledgement*/ None,
            move |state| {
                state.acknowledged_completion_contexts.retain(|completion| {
                    completion.pending
                        || !metadata
                            .completion_source_items
                            .contains(&completion.item.item)
                });
                if advance_window {
                    state.install_prepared_auto_compact_window(
                        metadata.window_number,
                        metadata.window_ids,
                    );
                }
                state
                    .history
                    .extend_rejected_audio_file_ids(rejected_audio_file_ids);
                state.replace_annotated_history(
                    items,
                    Some(reference_context_item),
                    HistoryReplacement::Compaction {
                        reviewer_compaction_hash: metadata.reviewer_compaction_hash,
                    },
                );
                if let Some(sequence) = state
                    .acknowledged_completion_contexts
                    .iter()
                    .filter_map(|completion| completion.item.metadata.as_ref()?.history_sequence)
                    .max()
                {
                    state.history.reserve_input_sequence_through(sequence);
                }
                state.reasoning_effort_pin = ReasoningEffortPin::Compacted;
                state.history.set_world_state_baseline(world_state_baseline);
                state
                    .history
                    .set_compacted_prefix_len(Some(compacted_prefix_len));
                if let Some(activity) = activity
                    && let Some(cutoff) = activity_cutoff
                {
                    // This is the accepted request's frozen prefix, not its retained live suffix.
                    activity.retire_through(cutoff);
                }
                state.queue_pending_session_start_source(codex_hooks::SessionStartSource::Compact);
                state.history.clone().into_shared_annotated_items()
            },
        )?;
        let installed = self.publication_result(receiver).await?;
        if let Some((trace, input)) = trace {
            trace
                .record_local_install(input.raw_items(), installed.iter().map(|entry| &entry.item));
        }
        Ok(Some(PublishedCompaction {
            history: installed,
            compacted_prefix_len,
        }))
    }
}

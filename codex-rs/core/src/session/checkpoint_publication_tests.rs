use super::*;
use codex_extension_api::RestoredSkillsInventory;
use codex_history::CodexHarnessMetadata;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn reconciliation_ignores_checkpoint_items_in_the_live_suffix() -> anyhow::Result<()> {
    let (session, turn) = make_session_and_context().await;
    let evidence = user_message("evidence retained by the checkpoint");
    session
        .replace_history(vec![evidence.clone()], /*reference_context_item*/ None)
        .await;
    let checkpoint = |encrypted_content: &str| ResponseItem::Compaction {
        id: Some(codex_protocol::ResponseItemId::new("cmp")),
        encrypted_content: encrypted_content.to_string(),
        internal_chat_message_metadata_passthrough: None,
    };
    let accepted = checkpoint("accepted checkpoint");
    let mut live_suffix = [
        ResponseItemEnvelope::new(user_message("input received after capture")),
        ResponseItemEnvelope::new(checkpoint("checkpoint-shaped item after capture")),
    ];
    let prefix = {
        let mut state = session.state.lock().await;
        let prefix = CompactionPrefix {
            generation: state.history.history_version(),
            len: state.history.annotated_items().len(),
            auth_owner: session.services.model_client.auth_owner(),
        };
        state
            .history
            .record_annotated_items(&mut live_suffix, turn.model_info().truncation_policy.into());
        prefix
    };
    let installed = session
        .publish_compacted_history(
            vec![
                evidence.into(),
                accepted.clone().into(),
                user_message("pending context after the checkpoint").into(),
            ],
            turn.to_turn_context_item(),
            WorldStateSnapshot::default(),
            Default::default(),
            CompactedHistoryInstallation::Prefix(
                PrefixCompactionInstallation {
                    prefix,
                    prefix_context: Vec::new(),
                    initial_context: Vec::new(),
                    reset_world_state_sections: Vec::new(),
                    model_info: turn.model_info(),
                    completion_source_items: Vec::new(),
                    compaction_response_id: "accepted".to_string(),
                    compaction_summary_tokens: None,
                    reviewer_compaction_hash: None,
                    turn_context: &turn,
                    started_item: None,
                },
                /*activity_cutoff*/ None,
            ),
        )
        .await?
        .expect("published prepared checkpoint");
    assert_eq!(&installed.history[3..], &live_suffix);
    assert_eq!(
        installed.checkpoint_context(),
        Some((&installed.history[..1], &accepted)),
    );
    Ok(())
}

#[tokio::test]
async fn direct_checkpoint_publication_sanitizes_media_before_certification_and_installation() {
    let (mut session, turn, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        |_| {},
    )
    .await;
    let rollout_path =
        attach_thread_persistence(Arc::get_mut(&mut session).expect("unique session")).await;
    let item = ResponseItemEnvelope::new(
        serde_json::from_value(serde_json::json!({
            "type": "message", "role": "developer",
            "content": [{"type": "input_image", "image_url": "data:image/png;base64,payload"}],
        }))
        .expect("media input"),
    );
    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    let installed = session
        .replace_compacted_history(
            vec![item],
            turn.to_turn_context_item(),
            WorldStateSnapshot::default(),
            Default::default(),
            CompactedHistoryMetadata {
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
        )
        .await
        .expect("published media-free checkpoint")
        .expect("complete checkpoint installed");
    assert!(
        !serde_json::to_string(
            &installed
                .iter()
                .map(|envelope| &envelope.item)
                .collect::<Vec<_>>()
        )
        .unwrap()
        .contains("data:image/png")
    );
    assert_eq!(
        installed.as_slice(),
        session.clone_history().await.annotated_items()
    );
    let InitialHistory::Resumed(resumed) = RolloutRecorder::get_rollout_history(&rollout_path)
        .await
        .expect("cold read")
    else {
        panic!("saved history");
    };
    let checkpoint = resumed
        .history
        .iter()
        .rev()
        .find_map(|item| match item {
            RolloutItem::Compacted(checkpoint) => Some(checkpoint),
            _ => None,
        })
        .expect("saved checkpoint");
    let mut persisted = installed.as_ref().clone();
    for item in &mut persisted {
        item.metadata.get_or_insert_default();
    }
    assert_eq!(checkpoint.replacement_history.as_ref(), Some(&persisted));
    assert_eq!(
        checkpoint.replacement_history_media_sanitized_prefix_len,
        Some(1)
    );
    assert!(!checkpoint.replacement_history_media_repair);
}

#[tokio::test]
async fn checkpoint_and_cold_reconstruction_preserve_full_mcp_union_and_latest_empty_catalog() {
    let (mut session, turn, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        |_| {},
    )
    .await;
    let rollout_path =
        attach_thread_persistence(Arc::get_mut(&mut session).expect("unique session")).await;
    let catalog = |promoted: serde_json::Value| -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(serde_json::from_value(serde_json::json!({
            "type": "message", "role": "developer",
            "content": [{"type": "input_text", "text": format!(
                "<skills_instructions>\n<promoted_skills>{promoted}</promoted_skills>\n## Skills\n</skills_instructions>"
            )}],
            "internal_chat_message_metadata_passthrough": {"content_item_kinds": ["skills.catalog"]}
        })).expect("catalog"))
    };
    let mut first = ResponseItemEnvelope::new(crate::context::ContextualUserFragment::into(
        crate::context::McpServerUseInstructions::new(
            codex_mcp::McpServerKey::unscoped("accepted"),
            "[]".to_string(),
        ),
    ));
    first.metadata = Some(CodexHarnessMetadata {
        user_input_order: Some(11),
        ..Default::default()
    });
    let mut second = first.clone();
    second.metadata.as_mut().expect("metadata").user_input_order = Some(12);
    let empty = catalog(serde_json::json!([]));
    let mut source = vec![
        first.clone(),
        catalog(serde_json::json!([{
            "authorityKindHex": "686f7374", "authorityIdHex": "61", "packageHex": "62"
        }])),
        second.clone(),
        empty.clone(),
        ResponseItemEnvelope {
            item: serde_json::from_value(serde_json::json!({
                "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "sampled the inventories"}]
            }))
            .expect("assistant sampling receipt"),
            metadata: Some(CodexHarnessMetadata {
                sampled_through_sequence: Some(4),
                ..Default::default()
            }),
        },
    ];
    session
        .state
        .lock()
        .await
        .history
        .record_annotated_items(&mut source, turn.model_info().truncation_policy.into());
    // Canonical recording stamps sampling metadata; preserve those exact accepted envelopes.
    let first = source[0].clone();
    let second = source[2].clone();
    let empty = source[3].clone();
    session
        .persist_rollout_items(
            &source
                .iter()
                .cloned()
                .map(RolloutItem::ResponseItem)
                .collect::<Vec<_>>(),
        )
        .await;
    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    let installed = session
        .replace_compacted_history(
            vec![ResponseItemEnvelope::new(user_message("retained user"))],
            turn.to_turn_context_item(),
            WorldStateSnapshot::default(),
            std::collections::BTreeSet::from(["rejected-before-cold-resume".to_string()]),
            CompactedHistoryMetadata {
                input_goal_ids: Default::default(),
                completion_source_items: Vec::new(),
                message: "summary".to_string(),
                compaction_summary_tokens: None,
                window_number,
                window_ids,
                compaction_response_id: None,
                compaction_model_hash: None,
                reviewer_compaction_hash: None,
            },
        )
        .await
        .expect("publish checkpoint")
        .expect("complete checkpoint installed");
    assert_eq!(
        &installed[..3],
        &[first.clone(), second.clone(), empty.clone()]
    );
    assert_eq!(
        installed.as_slice(),
        session.clone_history().await.annotated_items()
    );
    let checkpoint_metadata = installed
        .last()
        .expect("replacement-owned record")
        .metadata
        .as_ref()
        .expect("checkpoint metadata");
    assert_eq!(checkpoint_metadata.sampled_through_sequence, Some(4));
    let reconstructed = RolloutRecorder::get_rollout_history(&rollout_path)
        .await
        .expect("cold canonical read");
    let InitialHistory::Resumed(resumed) = &reconstructed else {
        panic!("resumed history");
    };
    let checkpoint = resumed
        .history
        .iter()
        .rev()
        .find_map(|item| match item {
            RolloutItem::Compacted(compacted) => compacted.replacement_history.as_ref(),
            _ => None,
        })
        .expect("checkpoint");
    // Compacted history stores a positional metadata array when any item has metadata.
    // Missing entries are serialized as defaults; live publication keeps their original shape.
    let mut persisted = installed.as_ref().clone();
    for item in &mut persisted {
        item.metadata.get_or_insert_default();
    }
    assert_eq!(checkpoint.as_slice(), persisted.as_slice());
    let (fresh, _) = make_session_and_context().await;
    fresh
        .record_initial_history(reconstructed)
        .await
        .expect("record reconstructed history");
    let restored = fresh.clone_history().await;
    assert_eq!(restored.annotated_items(), persisted.as_slice());
    assert!(
        restored
            .rejected_audio_file_ids()
            .contains("rejected-before-cold-resume")
    );
    let inventory = restored
        .annotated_items()
        .iter()
        .rev()
        .find_map(RestoredSkillsInventory::from_envelope)
        .expect("restored inventory");
    assert_eq!(inventory.envelope(), &persisted[2]);
}

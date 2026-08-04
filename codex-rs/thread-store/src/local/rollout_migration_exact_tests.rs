use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn exact_migration_uses_full_canonical_positions_and_preserves_media_timestamps() {
    for tools in [exact_rollback_catalog("replacement"), Vec::new()] {
        let home = TempDir::new().expect("create Codex home");
        let thread_id = ThreadId::new();
        let media = rollout_response_item(ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "retained image".to_string(),
                },
                ContentItem::InputImage {
                    image: ImageReference::File {
                        file_id: "opaque-retained-image".to_string(),
                    },
                    detail: None,
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        });
        let path = write_rollout(
            home.path(),
            thread_id,
            SessionSource::Cli,
            vec![media.clone()],
        );
        let mut lines = read_rollout(&path);
        let mut header = lines.remove(0);
        let RolloutItem::SessionMeta(metadata) = &mut header.item else {
            panic!("source metadata");
        };
        metadata.meta.dynamic_tools = Some(exact_rollback_catalog("creation"));
        let mut retained_media = lines.remove(0);
        retained_media.timestamp = "2025-01-03T11:59:00Z".to_string();
        let guardian = codex_rollout::decode_rollout_line(json!({
            "timestamp": TIMESTAMP,
            "type": "event_msg",
            "payload": {
                "type": "guardian_assessment",
                "id": "retired-but-canonical",
                "status": "in_progress",
                "action": {
                    "type": "network_access",
                    "target": "example.com",
                    "host": "example.com",
                    "protocol": "https",
                    "port": 443
                }
            }
        }))
        .expect("valid canonical retired event");
        let marker = RolloutLine {
            timestamp: TIMESTAMP.to_string(),
            ordinal: None,
            item: RolloutItem::EventMsg(EventMsg::ThreadRolledBack(ThreadRolledBackEvent {
                num_turns: 0,
                materialized_turns: Some(1),
                rollback_start_index: Some(4),
            })),
        };
        let mut copied_header = header.clone();
        let RolloutItem::SessionMeta(metadata) = &mut copied_header.item else {
            panic!("copied metadata");
        };
        metadata.meta.id = ThreadId::new();
        metadata.meta.session_id = metadata.meta.id.into();
        let mut checkpoint = compacted(vec![input_response_message("user", "removed checkpoint")]);
        let RolloutItem::Compacted(compacted) = &mut checkpoint else {
            panic!("checkpoint");
        };
        compacted.resume_metadata = Some(codex_history::CompactionResumeMetadata {
            next_item_ordinal: None,
            spawn_environment_grant: None,
            observation_clock_floor_ms: None,
            rejected_audio_file_ids: Default::default(),
            dynamic_tools: Some(Box::new(codex_history::DynamicToolsSnapshot {
                thread_id,
                tools: tools.clone(),
            })),
            multi_agent_version: Some(codex_protocol::protocol::MultiAgentVersion::V2),
            last_started_turn_id: Some("removed-turn".into()),
            turn_attribution: None,
            previous_turn_settings: None,
        });
        let checkpoint_timestamp = "2025-01-03T12:01:02Z".to_string();
        let source = vec![
            guardian,
            header, // Delayed authoritative metadata still occupies a canonical index.
            retained_media.clone(),
            copied_header, // Copied metadata is not removed until after exact coordinate mapping.
            RolloutLine {
                timestamp: checkpoint_timestamp.clone(),
                ordinal: None,
                item: checkpoint,
            },
            marker,
        ];
        fs::write(&path, serialize_rollout(&source)).expect("write exact source");
        let store = indexed_store(home.path()).await;
        let report = store
            .migrate_rollouts(apply_options())
            .await
            .expect("migrate exact source");
        assert_eq!(report.outcomes[0].status, RolloutMigrationStatus::Migrated);
        let migrated = read_rollout(&path);
        assert_eq!(
            migrated
                .iter()
                .filter(|line| matches!(&line.item, RolloutItem::ResponseItem(_)))
                .map(|line| (
                    line.timestamp.clone(),
                    serde_json::to_value(&line.item).expect("item")
                ))
                .collect::<Vec<_>>(),
            vec![(
                retained_media.timestamp,
                serde_json::to_value(media).expect("media")
            )]
        );
        assert!(
            !migrated
                .iter()
                .any(|line| matches!(&line.item, RolloutItem::Compacted(_)))
        );
        assert_eq!(
            migrated
                .iter()
                .filter_map(|line| match &line.item {
                    RolloutItem::DynamicToolsUpdated {
                        thread_id: owner,
                        tools,
                    } if *owner == thread_id => {
                        Some((line.timestamp.clone(), tools.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![(checkpoint_timestamp, tools.clone())],
        );
        let reopened_items = migrated
            .into_iter()
            .map(|line| line.item)
            .collect::<Vec<_>>();
        assert_eq!(
            codex_history::InitialHistory::Forked(reopened_items).get_dynamic_tools(),
            Some(tools),
        );
    }
}

#[tokio::test]
async fn invalid_exact_mapping_preserves_source_projection_and_recovery_artifacts() {
    let home = TempDir::new().expect("create Codex home");
    let thread_id = ThreadId::new();
    let path = write_rollout(
        home.path(),
        thread_id,
        SessionSource::Cli,
        vec![user_message("SOURCE_SENTINEL")],
    );
    let mut legacy = read_rollout(&path);
    let store = indexed_store(home.path()).await;
    store
        .migrate_rollouts(apply_options())
        .await
        .expect("seed projection");
    let projection = thread_history::projection_state(&store, thread_id)
        .await
        .expect("read projection")
        .expect("seeded projection");
    legacy.push(RolloutLine {
        timestamp: TIMESTAMP.to_string(),
        ordinal: None,
        item: RolloutItem::EventMsg(EventMsg::ThreadRolledBack(ThreadRolledBackEvent {
            num_turns: 0,
            materialized_turns: Some(1),
            rollback_start_index: Some(u64::MAX),
        })),
    });
    let original = serialize_rollout(&legacy);
    fs::write(&path, &original).expect("restore invalid exact legacy source");
    let journal = migration_journal_path(home.path(), thread_id);
    write_migration_journal(&journal).await.expect("journal");
    let staged = staged_rollout_path(&path).expect("stage path");
    let rewritten = rewritten_staged_rollout_path(&staged).expect("rewritten stage path");
    fs::write(&staged, b"staged recovery bytes").expect("stage");
    fs::write(&rewritten, b"rewritten recovery bytes").expect("rewritten stage");
    let recovery =
        [&journal, &staged, &rewritten].map(|path| fs::read(path).expect("read recovery artifact"));

    let report = store
        .migrate_rollouts(apply_options())
        .await
        .expect("report mapping failure");
    assert_failed_with_reason(
        &report.outcomes[0],
        RolloutMigrationFailureReason::LegacyRolloutConversionFailed,
    );
    assert_eq!(
        fs::read(&path).expect("preserved source"),
        original.as_bytes()
    );
    assert_eq!(
        [&journal, &staged, &rewritten]
            .map(|path| fs::read(path).expect("read preserved recovery artifact")),
        recovery
    );
    let after = thread_history::projection_state(&store, thread_id)
        .await
        .expect("read preserved projection")
        .expect("projection not deleted");
    assert_eq!(
        (after.next_byte_offset, after.next_ordinal),
        (projection.next_byte_offset, projection.next_ordinal)
    );
}

fn exact_rollback_catalog(name: &str) -> Vec<codex_protocol::dynamic_tools::DynamicToolSpec> {
    vec![codex_protocol::dynamic_tools::DynamicToolSpec::Function(
        codex_protocol::dynamic_tools::DynamicToolFunctionSpec {
            name: name.into(),
            description: format!("Resolve {name} resources"),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"resource": {"type": "string"}},
                "required": ["resource"],
                "additionalProperties": false,
            }),
            output_schema: None,
            defer_loading: true,
        },
    )]
}

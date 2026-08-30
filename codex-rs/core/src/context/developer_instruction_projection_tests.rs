use super::project_developer_instructions;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::context::HookAdditionalContext;
use crate::context_manager::updates::build_rendered_message;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;
use test_case::test_case;

fn other_developer_context(text: &str) -> HookAdditionalContext {
    HookAdditionalContext::new(
        text.to_owned(),
        ContentItemMetadata::developer_instructions(/*from_additional_requirements*/ false),
    )
}

#[test_case(Some("current"); "configured override")]
#[test_case(Some(""); "explicit empty")]
fn only_configuration_fragments_change(instructions: Option<&str>) {
    let unchanged = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(ResponseItemId::with_suffix("msg", "client-developer")),
        role: "developer".to_owned(),
        content: vec![ContentItem::InputText {
            text: "old".to_owned(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    let bundle = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(ResponseItemId::with_suffix("msg", "context")),
        role: "developer".to_owned(),
        content: vec![
            ContentItem::InputText {
                text: "old".to_owned(),
            },
            ContentItem::InputText {
                text: "managed policy".to_owned(),
            },
        ],
        phase: None,
        internal_chat_message_metadata_passthrough: Some(InternalChatMessageMetadataPassthrough {
            turn_id: Some("historical-turn".to_owned()),
            content_item_kinds: Some(vec![
                DeveloperInstructions::new("").content_kind(),
                ContentItemKind("managed_config.developer_instructions".to_owned()),
            ]),
            ..Default::default()
        }),
    };
    let mut input = vec![
        unchanged.clone(),
        bundle.clone(),
        ContextualUserFragment::into(DeveloperInstructions::new("duplicate old")),
    ];

    project_developer_instructions(&mut input, instructions);

    let mut expected_bundle = bundle;
    if let ResponseItem::Message {
        content,
        internal_chat_message_metadata_passthrough: Some(metadata),
        ..
    } = &mut expected_bundle
    {
        match instructions.filter(|text| !text.is_empty()) {
            Some(text) => {
                content[0] = ContentItem::InputText {
                    text: text.to_owned(),
                };
            }
            None => {
                content.remove(/*index*/ 0);
                metadata.content_item_kinds = Some(vec![ContentItemKind(
                    "managed_config.developer_instructions".to_owned(),
                )]);
            }
        }
    }
    assert_eq!(input, vec![unchanged, expected_bundle]);
    let once = input.clone();
    project_developer_instructions(&mut input, instructions);
    assert_eq!(input, once);
}

#[test]
fn a_role_can_add_instructions_to_a_history_without_a_configuration_fragment() {
    let previous =
        ContextualUserFragment::into(other_developer_context("retained client instructions"));
    let mut input = vec![previous.clone()];

    project_developer_instructions(&mut input, Some("role instructions"));

    assert_eq!(
        input,
        vec![
            ContextualUserFragment::into(DeveloperInstructions::new("role instructions")),
            previous,
        ]
    );
}

#[test]
fn unchanged_configuration_keeps_the_whole_initial_bundle() {
    let bundle = build_rendered_message(vec![
        DeveloperInstructions::new("current").render_fragment(),
        other_developer_context("other instructions").render_fragment(),
    ]);
    let mut input = bundle.into_iter().collect::<Vec<_>>();
    let expected = input.clone();

    project_developer_instructions(&mut input, Some("current"));

    assert_eq!(input, expected);

    project_developer_instructions(&mut input, /*instructions*/ None);
    assert_eq!(input, expected);
}

#[test_case(Some("resolved child instructions"); "replace and remove duplicate")]
#[test_case(Some(""); "remove explicit empty")]
#[test_case(None; "leave inherited policy unchanged")]
fn annotated_projection_keeps_source_metadata_with_the_surviving_record(
    instructions: Option<&str>,
) {
    use codex_history::CodexHarnessMetadata;
    use codex_history::ResponseItemEnvelope;
    let annotate = |item, sequence| ResponseItemEnvelope {
        item,
        metadata: Some(CodexHarnessMetadata {
            history_sequence: Some(sequence),
            sampled_through_sequence: Some(sequence),
            ..Default::default()
        }),
    };
    let original = vec![
        annotate(
            ContextualUserFragment::into(DeveloperInstructions::new("old")),
            11,
        ),
        annotate(
            ContextualUserFragment::into(DeveloperInstructions::new("duplicate")),
            12,
        ),
        annotate(
            ResponseItem::Message {
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputAudio {
                    audio: codex_protocol::models::AudioReference::File {
                        file_id: "source-audio".to_string(),
                    },
                }],
                status: None,
                phase: None,
                encrypted_content: None,
                internal_chat_message_metadata_passthrough: None,
            },
            13,
        ),
    ];
    let canonical = original.clone();
    let mut input = original.clone();
    project_developer_instructions(&mut input, instructions);
    let expected = match instructions {
        None => original.clone(),
        Some("") => vec![original[2].clone()],
        Some(text) => vec![
            ResponseItemEnvelope {
                item: ContextualUserFragment::into(DeveloperInstructions::new(text)),
                metadata: original[0].metadata.clone(),
            },
            original[2].clone(),
        ],
    };
    assert_eq!(input, expected);
    assert_eq!(original, canonical);
    project_developer_instructions(&mut input, instructions);
    assert_eq!(input, expected);
}

#[test]
fn inserted_child_instructions_do_not_borrow_following_record_metadata() {
    use codex_history::CodexHarnessMetadata;
    use codex_history::ResponseItemEnvelope;
    let retained = ResponseItemEnvelope {
        item: ContextualUserFragment::into(other_developer_context("keep this separate")),
        metadata: Some(CodexHarnessMetadata {
            history_sequence: Some(41),
            ..Default::default()
        }),
    };
    let mut input = vec![retained.clone()];
    project_developer_instructions(&mut input, Some("new child instructions"));
    assert_eq!(
        input,
        vec![
            ResponseItemEnvelope::new(ContextualUserFragment::into(DeveloperInstructions::new(
                "new child instructions"
            ))),
            retained,
        ]
    );
}

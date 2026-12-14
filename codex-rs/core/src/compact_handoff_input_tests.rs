use codex_context_fragments::ContextualUserFragment;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;
use serde_json::json;

use super::project;
use crate::config::RemoteCompactionHandoffInput;
use crate::context::UserShellCommand;

#[test]
fn default_input_keeps_the_prefix_up_to_the_trigger() -> Result<(), serde_json::Error> {
    let history: Vec<ResponseItem> = serde_json::from_value(json!([
        {"type": "compaction", "encrypted_content": "checkpoint"},
        {"type": "agent_message", "author": "/root/child", "recipient": "/root", "content": [
            {"type": "encrypted_content", "encrypted_content": "agent mail"}
        ]},
        {"type": "message", "role": "developer", "content": [
            {"type": "input_text", "text": "recorded instructions"}
        ]},
        {"type": "message", "role": "user", "content": [
            {"type": "input_image", "file_id": "file-image"},
            {"type": "input_audio", "file_id": "file-audio"}
        ]},
        {"type": "function_call_output", "call_id": "call_1", "output": [
            {"type": "encrypted_content", "encrypted_content": "result"}
        ]}
    ]))?;
    let mut source = vec![serde_json::from_value(json!({
        "type": "additional_tools",
        "role": "developer",
        "tools": [{"type": "function", "name": "historical_tool"}]
    }))?];
    source.extend(history);
    source.push(ResponseItem::CompactionTrigger {});

    assert_eq!(
        project(&source, RemoteCompactionHandoffInput::default()),
        source[..source.len() - 1]
    );
    Ok(())
}

#[test]
fn checkpoint_and_agent_filters_remove_only_their_own_history() -> Result<(), serde_json::Error> {
    let legacy_mail = json!({
        "author": "/root/child",
        "recipient": "/root",
        "content": "legacy mail",
        "trigger_turn": false
    })
    .to_string();
    let legacy_summary = format!("{}\nlegacy summary", crate::compact::SUMMARY_PREFIX);
    let source = json!([
        {"type": "compaction", "encrypted_content": "earlier checkpoint"},
        {"type": "context_compaction", "encrypted_content": "earlier context checkpoint"},
        {"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": legacy_summary}
        ]},
        {"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "tagged checkpoint"}
        ], "internal_chat_message_metadata_passthrough": {
            "content_item_kinds": ["compaction.summary"]
        }},
        {"type": "agent_message", "author": "/root/child", "recipient": "/root", "content": [
            {"type": "encrypted_content", "encrypted_content": "agent mail"}
        ]},
        {"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": legacy_mail}
        ]},
        {"type": "message", "id": "msg_mixed", "role": "user",
         "encrypted_content": "replay of mixed message", "content": [
            {"type": "input_text", "text": "attributed agent mail"},
            {"type": "input_text", "text": "genuine user question"}
        ], "internal_chat_message_metadata_passthrough": {
            "content_item_kinds": ["multi_agent.attributed_agent_message", "user.text"],
            "content_item_metadata": [{"provenance": {"type": "harness"}}, {"provenance": {"type": "user"}}]
        }},
        {"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": "ordinary assistant answer"}
        ]}
    ]);
    let history: Vec<ResponseItem> = serde_json::from_value(source.clone())?;
    let without_checkpoints = project(
        &history,
        RemoteCompactionHandoffInput {
            prior_checkpoints: false,
            ..Default::default()
        },
    );
    assert_eq!(without_checkpoints, history[4..]);

    let without_agent_mail = project(
        &history,
        RemoteCompactionHandoffInput {
            agent_messages: false,
            ..Default::default()
        },
    );
    assert_eq!(
        serde_json::to_value(without_agent_mail)?,
        json!([
            source[0], source[1], source[2], source[3],
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "genuine user question"}
            ], "internal_chat_message_metadata_passthrough": {
                "content_item_kinds": ["user.text"],
                "content_item_metadata": [{"provenance": {"type": "user"}}]
            }},
            source[7]
        ])
    );
    Ok(())
}

#[test]
fn omitting_results_also_excludes_model_visible_user_shell_commands() {
    let shell = UserShellCommand::new(
        "pwd",
        /*exit_code*/ 0,
        std::time::Duration::ZERO,
        "shell output",
    );
    let mut legacy = ContextualUserFragment::into(shell.clone());
    legacy.clear_internal_chat_message_metadata_passthrough();
    let items = [ContextualUserFragment::into(shell), legacy];
    let settings = RemoteCompactionHandoffInput {
        tool_results: false,
        ..Default::default()
    };
    assert!(project(&items, settings).is_empty());
}

#[test]
fn omitting_results_preserves_tool_pairing_and_does_not_change_frozen_source()
-> Result<(), serde_json::Error> {
    let source = json!([
        {"type": "message", "role": "developer", "content": [
            {"type": "input_text", "text": "do not replay"}
        ]},
        {"type": "function_call", "name": "lookup", "arguments": "{}", "call_id": "call_1"},
        {"type": "function_call_output", "id": "fco_original", "call_id": "call_1", "output": [
            {"type": "encrypted_content", "encrypted_content": "sensitive function result"}
        ]},
        {"type": "custom_tool_call", "name": "format", "input": "request", "call_id": "call_2"},
        {"type": "custom_tool_call_output", "call_id": "call_2", "output": "custom result"},
        {"type": "tool_search_call", "call_id": "call_3", "execution": "client", "arguments": {}},
        {"type": "tool_search_output", "call_id": "call_3", "status": "completed", "execution": "client",
         "tools": [{"name": "found_tool"}]}
    ]);
    let history: Vec<ResponseItem> = serde_json::from_value(source.clone())?;

    let projected = project(
        &history,
        RemoteCompactionHandoffInput {
            developer_instructions: false,
            tool_results: false,
            ..Default::default()
        },
    );

    assert_eq!(
        serde_json::to_value(projected)?,
        json!([
            source[1],
            {"type": "function_call_output", "call_id": "call_1", "output": "[Tool result omitted]"},
            source[3],
            {"type": "custom_tool_call_output", "call_id": "call_2", "output": "[Tool result omitted]"},
            source[5],
            {"type": "tool_search_output", "call_id": "call_3", "status": "completed",
             "execution": "client", "tools": []}
        ])
    );
    assert_eq!(serde_json::to_value(history)?, source);
    Ok(())
}

#[test]
fn omitting_media_preserves_text_and_filters_opaque_replay() -> Result<(), serde_json::Error> {
    let source = json!([
        {"type": "message", "role": "user", "encrypted_content": "original media replay", "content": [
            {"type": "input_text", "text": "<image>"},
            {"type": "input_image", "image_url": "data:image/png;base64,xxxxx"},
            {"type": "input_text", "text": "</image>"},
            {"type": "input_audio", "file_id": "file-audio"},
            {"type": "input_text", "text": "keep this text"}
        ], "internal_chat_message_metadata_passthrough": {
            "content_item_kinds": ["image.open", "user.image", "image.close", "user.audio", "user.text"],
            "content_item_metadata": [
                {"provenance": {"type": "harness", "hook": false}},
                {"provenance": {"type": "user"}},
                {"provenance": {"type": "harness", "hook": false}},
                {"provenance": {"type": "user"}},
                {"provenance": {"type": "user"}}
            ]
        }},
        {"type": "function_call_output", "call_id": "call_1", "output": [
            {"type": "input_image", "file_id": "file-image"},
            {"type": "input_text", "text": "keep this result"},
            {"type": "encrypted_content", "encrypted_content": "original result replay"}
        ]},
        {"type": "custom_tool_call_output", "call_id": "call_2", "output": [
            {"type": "input_audio", "audio_url": "data:audio/wav;base64,xxxxx"}
        ]},
        {"type": "image_generation_call", "status": "completed", "revised_prompt": "a cat",
         "result": "generated image bytes", "encrypted_content": "generated image replay"}
    ]);
    let history: Vec<ResponseItem> = serde_json::from_value(source.clone())?;

    assert_eq!(
        serde_json::to_value(project(
            &history,
            RemoteCompactionHandoffInput {
                media: false,
                ..Default::default()
            },
        ))?,
        json!([
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "keep this text"}
            ], "internal_chat_message_metadata_passthrough": {
                "content_item_kinds": ["user.text"],
                "content_item_metadata": [{"provenance": {"type": "user"}}]
            }},
            {"type": "function_call_output", "call_id": "call_1", "output": [
                {"type": "input_text", "text": "keep this result"}
            ]},
            {"type": "custom_tool_call_output", "call_id": "call_2", "output": "[Media omitted]"},
            {"type": "image_generation_call", "status": "completed", "revised_prompt": "a cat", "result": ""}
        ])
    );
    assert_eq!(serde_json::to_value(history)?, source);
    Ok(())
}

use super::*;
use pretty_assertions::assert_eq;

fn text(text: &str) -> UserInput {
    UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }
}

#[tokio::test]
async fn route_shaped_user_text_does_not_acquire_internal_provenance() {
    let input = vec![text("<agent_reply_route>quoted route</agent_reply_route>")];
    assert_eq!(
        AgentControlInput::User(input.clone())
            .into_request()
            .await
            .unwrap()
            .input,
        TurnInput::UserInput {
            content: input
                .into_iter()
                .map(ResolvedUserInput::from_client)
                .collect(),
            client_id: None,
        }
    );
}

#[tokio::test]
async fn attributed_input_keeps_original_input_separate_from_model_context() {
    let sender = codex_protocol::AgentInputIdentity {
        thread_id: ThreadId::new(),
        nickname: Some("sender".into()),
        agent_ref: None,
        task_path: None,
        role: None,
        model: None,
        reasoning_effort: None,
    };
    let recipient = codex_protocol::AgentInputIdentity {
        thread_id: ThreadId::new(),
        nickname: Some("recipient".into()),
        ..sender.clone()
    };
    let attribution = Box::new(codex_protocol::AgentInputAttribution {
        sender,
        recipient,
        sender_turn_id: "source-turn".into(),
        batch_id: None,
    });
    let input = AgentControlInput::AttributedAgentInput {
        content: vec![ResolvedUserInput::text("trusted envelope".to_string())],
        attribution: attribution.clone(),
        presentation: vec![text("payload")],
    };
    assert_eq!(
        input.into_request().await.unwrap().input,
        TurnInput::AgentInput {
            content: vec![ResolvedUserInput::text("trusted envelope".to_string())],
            presentation: AgentInputPresentation::AttributedInput {
                attribution,
                input: vec![text("payload")],
            },
        }
    );
}

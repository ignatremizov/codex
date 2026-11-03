//! Persist explicit active-turn delivery alongside otherwise ordinary queued user input.

use codex_core::CodexThread;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_core::TurnStartOptions;
use codex_thread_store::MAX_QUEUE_ITEMS;
use serde_json::Value;

use super::QueuedItem;
use std::collections::HashMap;

use crate::QueueServiceError;
use crate::QueuedItemService;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum QueueDelivery {
    #[default]
    NextTurn,
    Steer,
}

pub(super) fn encode_input(
    input: &TurnInput,
    delivery: QueueDelivery,
    metadata: Option<&HashMap<String, String>>,
    client_turn_id: Option<&str>,
) -> Result<String, QueueServiceError> {
    if delivery == QueueDelivery::NextTurn && metadata.is_none() && client_turn_id.is_none() {
        return Ok(serde_json::to_string(input)?);
    }
    let mut payload = serde_json::to_value(input)?;
    let Some(Value::Object(fields)) = payload.get_mut("UserInput") else {
        return Err(QueueServiceError::InvalidInput);
    };
    // Additive fields preserve the historical TurnInput payload for older readers.
    if delivery == QueueDelivery::Steer {
        fields.insert("queue_steer".to_string(), Value::Bool(true));
    }
    if let Some(metadata) = metadata {
        fields.insert(
            "responsesapi_client_metadata".to_string(),
            serde_json::to_value(metadata)?,
        );
    }
    if let Some(client_turn_id) = client_turn_id {
        fields.insert("client_turn_id".to_string(), client_turn_id.into());
    }
    Ok(serde_json::to_string(&payload)?)
}

pub(super) fn decode_input(
    payload: Value,
) -> Result<(TurnInput, QueueDelivery), serde_json::Error> {
    let delivery = if payload
        .get("UserInput")
        .and_then(|input| input.get("queue_steer"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        QueueDelivery::Steer
    } else {
        QueueDelivery::NextTurn
    };
    Ok((serde_json::from_value(payload)?, delivery))
}

impl QueuedItemService {
    /// Returns whether an unaccepted steer needs another dispatch attempt.
    pub(super) async fn dispatch_steers(
        &self,
        thread: &CodexThread,
    ) -> Result<bool, QueueServiceError> {
        let thread_id = thread.startup_metadata().thread_id;
        let _guard = self.dispatch_guard(thread_id).await;
        let mut pending = false;
        // Explicit steers can pass ordinary next-turn work without consuming it.
        for record in self
            .queue
            .list_page(thread_id, /*offset*/ 0, MAX_QUEUE_ITEMS)
            .await?
        {
            let queued_item_id = record.id.clone();
            let item = match QueuedItem::try_from(record) {
                Ok(item) => item,
                Err(error) => {
                    tracing::warn!(queued_item_id = %queued_item_id, %error, "discarding invalid queued item");
                    self.delete_locked(thread_id, queued_item_id).await?;
                    continue;
                }
            };
            if item.delivery != QueueDelivery::Steer {
                continue;
            }
            if !matches!(item.input, TurnInput::UserInput { .. }) {
                tracing::warn!(%queued_item_id, "discarding non-user queued input");
                self.delete_locked(thread_id, queued_item_id).await?;
                continue;
            }
            match thread
                .start_or_steer_turn(
                    TurnInputRequest::new(item.input)
                        .with_responses_metadata(item.responsesapi_client_metadata)
                        .on_start(TurnStartOptions {
                            client_turn_id: item.client_turn_id,
                            turn_trigger: Some("queue".to_string()),
                            ..Default::default()
                        }),
                )
                .await
            {
                Ok(TurnInputSubmission::Started { .. } | TurnInputSubmission::Steered { .. }) => {
                    self.delete_locked(thread_id, queued_item_id).await?;
                }
                Ok(TurnInputSubmission::Accepted) => {
                    unreachable!("queued user input must start, steer, or decline");
                }
                Ok(TurnInputSubmission::NotSubmitted { reason }) => {
                    tracing::debug!(%thread_id, ?reason, "queued steer deferred by core");
                    pending = true;
                    break;
                }
                Err(error) => {
                    tracing::warn!(%thread_id, %error, "failed to deliver queued steer");
                    pending = true;
                    break;
                }
            }
        }
        Ok(pending)
    }
}

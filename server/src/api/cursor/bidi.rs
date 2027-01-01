//! Accepts ordered Cursor Bidi append requests and routes them by request_id.

use crate::{
    cursor::{
        conversation::TransportCommand,
        protocol::{
            events,
            proto::{agent::v1 as agent, aiserver::v1 as ai},
        },
        transport::{TransportParent, TransportRegistry},
    },
    Error, Result,
};

pub struct DecodedAppend {
    pub request_id: String,
    pub seqno: i64,
    pub message: agent::AgentClientMessage,
}

impl DecodedAppend {
    pub fn model_id(&self) -> Option<&str> {
        let agent::agent_client_message::Message::RunRequest(request) =
            self.message.message.as_ref()?
        else {
            return None;
        };
        request
            .requested_model
            .as_ref()
            .map(|model| model.model_id.as_str())
            .filter(|model| !model.is_empty())
            .or_else(|| {
                request
                    .model_details
                    .as_ref()
                    .map(|model| model.model_id.as_str())
                    .filter(|model| !model.is_empty())
            })
    }

    pub fn conversation_id(&self) -> Option<&str> {
        let agent::agent_client_message::Message::RunRequest(request) =
            self.message.message.as_ref()?
        else {
            return None;
        };
        request.conversation_id.as_deref()
    }

    pub fn is_background_task_completion(&self) -> bool {
        let Some(agent::agent_client_message::Message::RunRequest(request)) =
            self.message.message.as_ref()
        else {
            return false;
        };
        matches!(
            request
                .action
                .as_ref()
                .and_then(|action| action.action.as_ref()),
            Some(agent::conversation_action::Action::BackgroundTaskCompletionAction(_))
        )
    }

    pub fn trace_metadata(&self) -> serde_json::Value {
        let Some(message) = self.message.message.as_ref() else {
            return serde_json::json!({
                "append_seqno": self.seqno,
                "message_type": "empty",
            });
        };
        let agent::agent_client_message::Message::RunRequest(request) = message else {
            return serde_json::json!({
                "append_seqno": self.seqno,
                "message_type": client_message_type(message),
            });
        };
        let (action_type, history_messages, history_images) = request
            .action
            .as_ref()
            .and_then(|action| action.action.as_ref())
            .map(|action| match action {
                agent::conversation_action::Action::UserMessageAction(action) => {
                    let history = action.conversation_history.as_ref();
                    (
                        "user_message",
                        history.map_or(0, |history| history.messages.len()),
                        history.map_or(0, history_image_count),
                    )
                }
                agent::conversation_action::Action::BackgroundTaskCompletionAction(_) => {
                    ("background_task_completion", 0, 0)
                }
                agent::conversation_action::Action::ExecutePlanAction(_) => ("execute_plan", 0, 0),
                agent::conversation_action::Action::SummarizeAction(_) => ("summarize", 0, 0),
                _ => ("other", 0, 0),
            })
            .unwrap_or(("none", 0, 0));
        let state = request.conversation_state.as_ref();
        serde_json::json!({
            "append_seqno": self.seqno,
            "message_type": "run_request",
            "conversation_id": request.conversation_id,
            "model_id": self.model_id(),
            "action_type": action_type,
            "conversation_history_messages": history_messages,
            "conversation_history_images": history_images,
            "root_message_count": state.map_or(0, |state| state.root_prompt_messages_json.len()),
            "turn_count": state.map_or(0, |state| state.turns.len()),
            "prefetched_blob_count": request.pre_fetched_blobs.len(),
        })
    }
}

fn client_message_type(message: &agent::agent_client_message::Message) -> &'static str {
    use agent::agent_client_message::Message;
    match message {
        Message::RunRequest(_) => "run_request",
        Message::ExecClientMessage(_) => "exec_client_message",
        Message::ExecClientControlMessage(_) => "exec_client_control_message",
        Message::KvClientMessage(_) => "kv_client_message",
        Message::ConversationAction(_) => "conversation_action",
        Message::InteractionResponse(_) => "interaction_response",
        Message::ClientHeartbeat(_) => "client_heartbeat",
        Message::PrewarmRequest(_) => "prewarm_request",
    }
}

fn history_image_count(history: &agent::ConversationHistory) -> usize {
    use agent::{
        conversation_history_message::Message,
        conversation_history_tool_result_content::Content as ToolContent,
        conversation_history_user_content::Content as UserContent,
    };
    history
        .messages
        .iter()
        .map(|message| match message.message.as_ref() {
            Some(Message::User(user)) => user
                .content
                .iter()
                .filter(|content| matches!(content.content, Some(UserContent::Image(_))))
                .count(),
            Some(Message::Tool(tool)) => tool
                .content
                .iter()
                .filter(|content| matches!(content.content, Some(ToolContent::Image(_))))
                .count(),
            _ => 0,
        })
        .sum()
}

#[tokio::test]
async fn official_append_removes_azure_credentials_and_preserves_unknown_fields() {
    let store = crate::store::Store::connect("sqlite::memory:").await.unwrap();
    use crate::cursor::protocol::connect;
    use prost::Message;
    // RunRequest.requested_model: model_id, parameters, azure_credentials, unknown field.
    let payload = [10, 13, 74, 11, 10, 1, b'm', 26, 0, 42, 0, 162, 6, 1, 42];
    let expected = [10, 11, 74, 9, 10, 1, b'm', 26, 0, 162, 6, 1, 42];
    for binary in [true, false] {
        let mut request = ai::BidiAppendRequest::default();
        if binary {
            request.data_binary = payload.to_vec();
        } else {
            request.data = hex::encode(payload);
        }
        for body in [request.encode_to_vec().into(), connect::encode_message(&request).unwrap()] {
            let clean = official_body(request.clone(), body.clone(), &store).await.unwrap();
            assert_eq!(clean[0], body[0]);
            let result: ai::BidiAppendRequest = connect::decode_unary(&clean).unwrap();
            if binary {
                assert_eq!(result.data_binary, expected);
            } else {
                assert_eq!(result.data, hex::encode(expected));
            }
            assert_eq!(official_body(result, clean.clone(), &store).await.unwrap(), clean);
        }
    }
}

pub(super) async fn official_body(
    mut request: ai::BidiAppendRequest,
    body: bytes::Bytes,
    store: &crate::store::Store,
) -> Result<bytes::Bytes> {
    use prost::Message;
    let binary = !request.data_binary.is_empty();
    let payload = if binary {
        std::mem::take(&mut request.data_binary)
    } else {
        hex::decode(&request.data)
            .map_err(|e| Error::Protocol(format!("invalid BidiAppend hex: {e}")))?
    };
    let clean = crate::cursor::protocol::repair::official_run_bytes(&payload)?;
    let history = crate::cursor::protocol::repair::official_history(
        store, clean.as_deref().unwrap_or(&payload),
    ).await?;
    let Some(clean) = history.or(clean) else {
        return Ok(body);
    };
    if binary {
        request.data.clear();
        request.data_binary = clean;
    } else {
        request.data = hex::encode(clean);
    }
    if body.first() == Some(&0) {
        crate::cursor::protocol::connect::encode_message(&request)
    } else {
        Ok(request.encode_to_vec().into())
    }
}

pub fn decode(request: &ai::BidiAppendRequest) -> Result<DecodedAppend> {
    let request_id = request
        .request_id
        .as_ref()
        .map(|id| id.request_id.as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::Protocol("BidiAppend request_id is required".into()))?;
    let payload = if !request.data_binary.is_empty() {
        request.data_binary.clone()
    } else if !request.data.is_empty() {
        hex::decode(&request.data)
            .map_err(|error| Error::Protocol(format!("invalid BidiAppend hex: {error}")))?
    } else {
        return Err(Error::Protocol(
            "BidiAppend contains no AgentClientMessage".into(),
        ));
    };
    Ok(DecodedAppend {
        request_id: request_id.into(),
        seqno: request.append_seqno,
        message: crate::cursor::protocol::repair::decode_client_message(payload.as_slice())?,
    })
}

/// 把一条 AgentClientMessage 投递给已有 Transport；BidiAppend 与 HTTP/2 Run 共用。
pub async fn deliver(
    handle: &crate::cursor::transport::TransportHandle,
    seqno: i64,
    message: agent::AgentClientMessage,
) -> Result<()> {
    if matches!(
        message.message.as_ref(),
        Some(agent::agent_client_message::Message::ClientHeartbeat(_))
    ) {
        handle.emit(&events::heartbeat())?;
    }
    handle
        .command(TransportCommand::Append {
            seqno,
            message: Box::new(message),
        })
        .await
}

pub async fn append(
    registry: &TransportRegistry,
    request: DecodedAppend,
    parent: Option<TransportParent>,
) -> Result<ai::BidiAppendResponse> {
    let replace_closing = request.model_id().is_some();
    let handle = registry
        .get_or_create_for_append(&request.request_id, replace_closing)
        .await?;
    let _admission = handle.admit()?;
    if let Some(conversation_id) = request.conversation_id() {
        handle.set_conversation_id(conversation_id)?;
    }
    if let Some(parent) = parent {
        handle.set_parent(parent)?;
    }
    deliver(&handle, request.seqno, request.message).await?;
    Ok(ai::BidiAppendResponse {})
}

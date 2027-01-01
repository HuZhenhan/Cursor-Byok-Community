//! 容错解码 Cursor 客户端消息。
//!
//! Cursor 的本地 agent host 会附带由更新客户端序列化的 `conversation_state`。当服务端携带的
//! 协议快照读不懂这段字节时，整条运行请求会在调用模型之前失败。这里在解码失败时保留其余字段、
//! 仅丢弃客户端检查点，历史改由本地检查点恢复。
use crate::{
    cursor::protocol::proto::agent::v1 as agent,
    Result,
};

const RUN_REQUEST_FIELD: u64 = 1;
const CONVERSATION_STATE_FIELD: u64 = 1;

/// 解码一帧 `AgentClientMessage`，必要时降级去掉不可解析的 `conversation_state`。
pub(crate) fn decode_client_message(bytes: &[u8]) -> Result<agent::AgentClientMessage> {
    match agent::AgentClientMessage::decode(bytes) {
        Ok(message) => Ok(message),
        Err(error) => {
            dump_undecodable_frame(bytes);
            let Some(repaired) = drop_conversation_state(bytes) else {
                return Err(error.into());
            };
            let message =
                agent::AgentClientMessage::decode(repaired.as_slice()).map_err(|_| error)?;
            tracing::warn!(
                "Cursor client message carried an unreadable conversation_state; continuing without the client checkpoint"
            );
            Ok(message)
        }
    }
}

use prost::Message;

/// 把无法解析的帧落盘，便于按真实字节修正协议定义。
fn dump_undecodable_frame(bytes: &[u8]) {
    let Ok(root) = crate::config::managed_data_dir() else {
        return;
    };
    let dir = root.join("debug");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("client-message-decode-fail.bin");
    if std::fs::write(&path, bytes).is_ok() {
        tracing::warn!(path = %path.display(), len = bytes.len(), "dumped undecodable Cursor client message");
    }
}

/// 去掉 `AgentRunRequest.conversation_state`，其余字段原样保留。
fn drop_conversation_state(bytes: &[u8]) -> Option<Vec<u8>> {
    let run_request = field_payload(bytes, RUN_REQUEST_FIELD)?;
    let stripped = strip_field(run_request, CONVERSATION_STATE_FIELD)?;
    Some(encode_length_delimited(RUN_REQUEST_FIELD, &stripped))
}

/// 返回指定字段（长度前缀类型）的内容。
fn field_payload(bytes: &[u8], number: u64) -> Option<&[u8]> {
    for (field_number, raw) in split_fields(bytes)? {
        if field_number != number {
            continue;
        }
        let (key, after_key) = read_varint(raw, 0)?;
        if key & 7 != 2 {
            return None;
        }
        let (length, after_length) = read_varint(raw, after_key)?;
        return raw.get(after_length..after_length.checked_add(length as usize)?);
    }
    None
}

/// 删除指定字段并重新拼装本层字节；目标字段不存在时返回 `None`。
fn strip_field(bytes: &[u8], number: u64) -> Option<Vec<u8>> {
    let mut removed = false;
    let mut out = Vec::with_capacity(bytes.len());
    for (field_number, raw) in split_fields(bytes)? {
        if field_number == number {
            removed = true;
            continue;
        }
        out.extend_from_slice(raw);
    }
    removed.then_some(out)
}

/// 只修改官方 Run 的模型凭据，保留协议快照尚不认识的字段及原始会话状态。
pub(crate) fn official_run_bytes(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    fn rewrite(bytes: &[u8], depth: u8) -> Option<Option<Vec<u8>>> {
        let mut out = Vec::new();
        let mut start = 0;
        let mut offset = 0;
        for (tag, raw) in split_fields(bytes)? {
            let next = match (depth, tag) {
                (0, RUN_REQUEST_FIELD) => Some(1),
                (1, 3 | 9) => Some(tag as u8), // ModelDetails / RequestedModel
                (3, 8..=10) | (9, 4..=6) => None,
                _ => {
                    offset += raw.len();
                    continue;
                }
            };
            let replacement = if let Some(child) = next {
                let Some(data) = rewrite(field_payload(raw, tag)?, child)? else {
                    offset += raw.len();
                    continue;
                };
                encode_length_delimited(tag, &data)
            } else {
                Vec::new()
            };
            out.extend_from_slice(&bytes[start..offset]);
            out.extend_from_slice(&replacement);
            offset += raw.len();
            start = offset;
        }
        if start == 0 {
            return Some(None);
        }
        out.extend_from_slice(&bytes[start..]);
        Some(Some(out))
    }
    rewrite(bytes, 0).ok_or_else(|| crate::Error::Protocol("invalid official Run payload".into()))
}

/// 旧 BYOK 会话首条 system 的 content 为文本块数组。仅更新转发副本并预取新 Blob，
/// 不覆盖原始内容寻址数据，也不重新序列化客户端的未知字段。
pub(crate) async fn official_history(
    store: &crate::store::Store,
    bytes: &[u8],
) -> Result<Option<Vec<u8>>> {
    use crate::store::BlobId;
    let Some(run) = field_payload(bytes, RUN_REQUEST_FIELD) else { return Ok(None) };
    let Some(state) = field_payload(run, CONVERSATION_STATE_FIELD) else { return Ok(None) };
    let Some(root) = field_payload(state, 1) else { return Ok(None) };
    let Ok(id) = BlobId::from_bytes(root) else { return Ok(None) };
    let Some(raw) = store.get_blob(&id).await? else { return Ok(None) };
    let Some(value) = normalize_system(&raw) else { return Ok(None) };
    let new_id = store.put_blob(&value, &[]).await?;
    let blob = agent::PreFetchedBlob { id: new_id.as_bytes().to_vec(), value };
    let state = replace_first(state, 1, &blob.id)?;
    let mut run = replace_first(run, CONVERSATION_STATE_FIELD, &state)?;
    run.extend(encode_length_delimited(17, &blob.encode_to_vec()));
    Ok(Some(replace_first(bytes, RUN_REQUEST_FIELD, &run)?))
}

fn normalize_system(raw: &[u8]) -> Option<Vec<u8>> {
    let mut message: serde_json::Value = serde_json::from_slice(raw).ok()?;
    if message["role"] != "system" { return None; }
    let mut text = String::new();
    for part in message["content"].as_array()? {
        if part["type"] != "text" { return None; }
        text.push_str(part["text"].as_str()?);
    }
    message["content"] = text.into();
    serde_json::to_vec(&message).ok()
}

fn replace_first(bytes: &[u8], tag: u64, value: &[u8]) -> Result<Vec<u8>> {
    let mut offset = 0;
    for (number, field) in split_fields(bytes).unwrap_or_default() {
        if number == tag {
            let mut out = bytes[..offset].to_vec();
            out.extend(encode_length_delimited(tag, value));
            out.extend_from_slice(&bytes[offset + field.len()..]);
            return Ok(out);
        }
        offset += field.len();
    }
    Err(crate::Error::Protocol("missing official history field".into()))
}

fn encode_length_delimited(number: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    write_varint((number << 3) | 2, &mut out);
    write_varint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn write_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_varint(bytes: &[u8], mut cursor: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes.get(cursor)?;
        cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, cursor));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// 逐字段切分一层 protobuf 字节，返回字段号与包含 tag 的原始切片。
fn split_fields(bytes: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut fields = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let start = cursor;
        let (key, after_key) = read_varint(bytes, cursor)?;
        cursor = after_key;
        cursor = match key & 7 {
            0 => read_varint(bytes, cursor)?.1,
            1 => cursor.checked_add(8).filter(|end| *end <= bytes.len())?,
            2 => {
                let (length, after_length) = read_varint(bytes, cursor)?;
                after_length
                    .checked_add(length as usize)
                    .filter(|end| *end <= bytes.len())?
            }
            5 => cursor.checked_add(4).filter(|end| *end <= bytes.len())?,
            _ => return None,
        };
        fields.push((key >> 3, &bytes[start..cursor]));
    }
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn official_history_prefetches_string_system_without_mutating_original() {
        let store = crate::store::Store::connect("sqlite::memory:").await.unwrap();
        let old = br#"{"role":"system","content":[{"type":"text","text":"hello"}]}"#;
        let id = store.put_blob(old, &[]).await.unwrap();
        let mut state = encode_length_delimited(1, id.as_bytes());
        state.extend(encode_length_delimited(1, &[5;32]));
        let original = message_with_state(&state);
        let bytes = official_history(&store, &original).await.unwrap().unwrap();
        let run = field_payload(&bytes, 1).unwrap();
        let blob = agent::PreFetchedBlob::decode(field_payload(run, 17).unwrap()).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&blob.value).unwrap();
        assert_eq!(json["content"], "hello");
        let state = agent::ConversationStateStructure::decode(field_payload(run, 1).unwrap()).unwrap();
        assert_eq!(state.root_prompt_messages_json, vec![blob.id, vec![5;32]]);
        assert_eq!(store.get_blob(&id).await.unwrap().unwrap(), old);
        assert!(official_history(&store, &bytes).await.unwrap().is_none());
    }

    fn message_with_state(state: &[u8]) -> Vec<u8> {
        let mut run_request = encode_length_delimited(CONVERSATION_STATE_FIELD, state);
        run_request.extend_from_slice(&encode_length_delimited(5, b"conversation"));
        encode_length_delimited(RUN_REQUEST_FIELD, &run_request)
    }

    #[test]
    fn readable_state_is_decoded_as_is() {
        let bytes = message_with_state(&encode_length_delimited(1, b"prompt"));
        assert!(decode_client_message(&bytes).is_ok());
    }

    #[test]
    fn unreadable_state_is_dropped() {
        // 0x3f 的 wire type 是 7，任何 protobuf 解析器都会拒绝。
        let bytes = message_with_state(&[0x3f, 0x0f]);
        assert!(agent::AgentClientMessage::decode(bytes.as_slice()).is_err());

        let repaired = drop_conversation_state(&bytes).expect("repaired frame");
        let message = agent::AgentClientMessage::decode(repaired.as_slice()).expect("decoded");
        let Some(agent::agent_client_message::Message::RunRequest(run)) = message.message else {
            panic!("run request preserved");
        };
        assert!(run.conversation_state.is_none());
        assert_eq!(run.conversation_id.as_deref(), Some("conversation"));
    }

    #[test]
    fn frame_without_state_is_left_untouched() {
        let run_request = encode_length_delimited(5, b"conversation");
        let bytes = encode_length_delimited(RUN_REQUEST_FIELD, &run_request);
        assert!(drop_conversation_state(&bytes).is_none());
    }
}

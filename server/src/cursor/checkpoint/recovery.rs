//! Restores Conversation Messages and pending Tool state from a checkpoint.
use std::collections::HashSet;

use prost::Message;

use crate::{
    cursor::{checkpoint::messages, protocol::proto::agent::v1 as pb},
    model::CanonicalMessage,
    store::BlobId,
    Error, Result,
};

use super::CheckpointBuilder;

impl CheckpointBuilder {
    pub async fn import_prefetched(&self, blobs: &[pb::PreFetchedBlob]) -> Result<()> {
        for blob in blobs {
            let expected = BlobId::from_bytes(&blob.id)?;
            let actual = self.store.put_blob(&blob.value, &[]).await?;
            if expected != actual {
                return Err(Error::Protocol(format!(
                    "prefetched Blob hash mismatch: {}",
                    expected.to_base64()
                )));
            }
        }
        Ok(())
    }

    pub async fn hydrate_messages(
        &self,
        state: Option<&pb::ConversationStateStructure>,
    ) -> Result<Vec<CanonicalMessage>> {
        let mut messages = Vec::new();
        let mut seen = HashSet::new();
        let Some(state) = state else {
            return Ok(messages);
        };
        // Cursor 自己压缩上下文后会在 summary_archive 里列出被摘要替换掉的旧根消息，
        // 模型只能看到摘要消息和未摘要的尾部；根列表本身仍保留完整历史，所以这里必须
        // 按 archive 过滤，否则压缩后的上下文会被重新展开成全部旧消息与旧截图。
        let (summarized, summary_message) = self.summary_archive(state).await?;
        let mut roots: Vec<BlobId> = Vec::with_capacity(state.root_prompt_messages_json.len());
        let mut summary_slot = None;
        for raw_id in &state.root_prompt_messages_json {
            let id = BlobId::from_bytes(raw_id)?;
            if summarized.contains(&id) {
                summary_slot.get_or_insert(roots.len());
                continue;
            }
            roots.push(id);
        }
        if let Some(summary_id) = summary_message {
            if !roots.contains(&summary_id) {
                let slot = summary_slot.unwrap_or(roots.len()).min(roots.len());
                roots.insert(slot, summary_id);
            }
        }
        for (ordinal, id) in roots.into_iter().enumerate() {
            let Some(data) = self.sync.get(&id).await? else {
                return Err(Error::Protocol(format!(
                    "missing message Blob {}",
                    id.to_base64()
                )));
            };
            let message =
                messages::decode(&data, format!("cursor-root:{}:{ordinal}", id.to_base64()))?;
            // Cursor 会把同一个根 Blob 重复写进 root_prompt_messages_json，而一个 Checkpoint
            // 里同一个 message_id 只能出现一次，因此重复的根只保留首次出现。
            if seen.insert(message.message_id.clone()) {
                messages.push(message);
            }
        }
        Ok(messages)
    }

    /// 读取 Cursor 压缩摘要归档：被摘要替换的根 Blob 集合与摘要消息 Blob。
    async fn summary_archive(
        &self,
        state: &pb::ConversationStateStructure,
    ) -> Result<(HashSet<BlobId>, Option<BlobId>)> {
        let mut summarized = HashSet::new();
        let Some(raw_id) = state.summary_archive.as_deref() else {
            return Ok((summarized, None));
        };
        let archive_id = BlobId::from_bytes(raw_id)?;
        let Some(data) = self.sync.get(&archive_id).await? else {
            return Ok((summarized, None));
        };
        let Ok(archive) = pb::ConversationSummaryArchive::decode(data.as_slice()) else {
            return Ok((summarized, None));
        };
        for raw in &archive.summarized_messages {
            if let Ok(id) = BlobId::from_bytes(raw) {
                summarized.insert(id);
            }
        }
        let summary_message = (!archive.summary_message.is_empty())
            .then(|| BlobId::from_bytes(&archive.summary_message).ok())
            .flatten();
        Ok((summarized, summary_message))
    }
}

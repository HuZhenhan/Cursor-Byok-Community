//! Maintains stable append-only Cursor root messages.
use crate::{cursor::checkpoint::messages, model::CanonicalMessage, store::BlobId, Error, Result};

use super::CheckpointBuilder;

#[derive(Clone)]
pub(super) struct RootFrontier {
    pub(super) ids: Vec<BlobId>,
    pub(super) generated: Vec<Vec<u8>>,
    pub(super) base_count: usize,
}

impl CheckpointBuilder {
    pub(super) async fn project_roots(
        &mut self,
        messages: &[CanonicalMessage],
    ) -> Result<Vec<BlobId>> {
        let wire_messages = projected_roots(&self.instructions, messages, &self.model)?;
        self.ensure_roots()?;
        let replacement = self
            .roots
            .as_ref()
            .and_then(|roots| changed_system_root(roots, &wire_messages));
        if let Some(message) = replacement {
            let id = self.sync.persist(&message, &[]).await?;
            self.roots
                .as_mut()
                .ok_or_else(|| Error::Protocol("Cursor root frontier was not initialized".into()))?
                .ids[0] = id;
        }
        let roots = self
            .roots
            .as_mut()
            .ok_or_else(|| Error::Protocol("Cursor root frontier was not initialized".into()))?;
        if wire_messages.len() < roots.ids.len() {
            return Err(Error::Protocol(format!(
                "Cursor stable history shrank from {} to {} roots",
                roots.ids.len(),
                wire_messages.len()
            )));
        }
        for (index, expected) in roots.generated.iter().enumerate() {
            let wire_index = roots.base_count + index;
            if wire_messages.get(wire_index) != Some(expected) {
                return Err(Error::Protocol(format!(
                    "Cursor stable root changed at index {wire_index}"
                )));
            }
        }
        for message in wire_messages.iter().skip(roots.ids.len()) {
            roots.ids.push(self.sync.persist(message, &[]).await?);
            roots.generated.push(message.clone());
        }
        Ok(roots.ids.clone())
    }

    fn ensure_roots(&mut self) -> Result<()> {
        if self.roots.is_some() {
            return Ok(());
        }
        // 客户端可能把同一个根 Blob 重复列在 root_prompt_messages_json 里；
        // 根前沿按首次出现去重，否则重复的根会一直被投影回客户端。
        let mut ids = Vec::with_capacity(self.base.root_prompt_messages_json.len());
        for id in &self.base.root_prompt_messages_json {
            let id = BlobId::from_bytes(id)?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        self.roots = Some(RootFrontier {
            base_count: ids.len(),
            ids,
            generated: Vec::new(),
        });
        Ok(())
    }

    pub(super) async fn replace_roots(
        &mut self,
        messages: &[CanonicalMessage],
    ) -> Result<Vec<BlobId>> {
        let wire_messages = projected_roots(&self.instructions, messages, &self.model)?;
        self.ensure_roots()?;
        let previous_system = self
            .roots
            .as_ref()
            .and_then(|roots| roots.ids.first())
            .cloned();
        let mut ids = Vec::with_capacity(wire_messages.len());
        for (index, message) in wire_messages.iter().enumerate() {
            if index == 0
                && previous_system
                    .as_ref()
                    .is_some_and(|id| *id == BlobId::digest(message))
            {
                ids.push(previous_system.clone().expect("checked system root"));
            } else {
                ids.push(self.sync.persist(message, &[]).await?);
            }
        }
        self.roots = Some(RootFrontier {
            base_count: ids.len(),
            ids: ids.clone(),
            generated: Vec::new(),
        });
        Ok(ids)
    }
}

/// 生成根消息投影，同一个 Blob 只保留首次出现。
///
/// 根消息是内容寻址的 Blob 序列，而一个 Checkpoint 里同一条消息只能出现一次：
/// 客户端回传的重复根、以及重复投影出的同一段内容都必须折叠掉，否则会写出重复的根，
/// 下一次请求又会被水合成重复的 message_id。
fn projected_roots(
    instructions: &str,
    messages: &[CanonicalMessage],
    model: &str,
) -> Result<Vec<Vec<u8>>> {
    let mut seen = std::collections::HashSet::new();
    let mut projected = Vec::new();
    for message in messages::stable_messages(instructions, messages, model)? {
        if seen.insert(BlobId::digest(&message)) {
            projected.push(message);
        }
    }
    Ok(projected)
}

fn changed_system_root(roots: &RootFrontier, messages: &[Vec<u8>]) -> Option<Vec<u8>> {
    roots
        .ids
        .first()
        .zip(messages.first())
        .filter(|(current, message)| **current != BlobId::digest(message))
        .map(|(_, message)| message.clone())
}

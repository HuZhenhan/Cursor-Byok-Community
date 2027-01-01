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
        let initializing = self.roots.is_none();
        self.ensure_roots()?;
        if initializing {
            // 旧检查点只保留 Blob ID；仅在本轮首次发布时升级相同的 BYOK 用户消息。
            if let Some(roots) = self.roots.as_mut() {
                for (id, wire) in roots.ids.iter_mut().zip(&wire_messages) {
                    if !wire.starts_with(br#"{"role":"user""#) || *id == BlobId::digest(wire) {
                        continue;
                    }
                    if let Some(old) = self.store.get_blob(id).await? {
                        if let Some(fixed) = legacy_user_root(&old, wire) {
                            *id = self.sync.persist(&fixed, &[]).await?;
                        }
                    }
                }
            }
        }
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

fn legacy_user_root(old: &[u8], wire: &[u8]) -> Option<Vec<u8>> {
    use serde_json::Value;
    let previous: Value = serde_json::from_slice(old).ok()?;
    if !previous["id"].as_str()?.starts_with("runtime:")
        || previous != serde_json::from_slice::<Value>(wire).ok()?
    {
        return None;
    }
    let raw = std::str::from_utf8(wire).ok()?;
    let mut fixed = raw.replacen(r"<user_query>\r\n", r"<user_query>\n", 1);
    if fixed != raw {
        // 只调整标签后的分隔符；恢复模型历史时还原，避免同一消息 ID 的内容变化。
        fixed.pop();
        fixed.push_str(r#","byokQueryCrlf":true}"#);
    }
    Some(fixed.into_bytes())
}

#[test]
fn rollback_recognizes_legacy_root_without_changing_model_history() {
    let old = br#"{"content":[{"text":"<user_query>\r\nhello\r\nworld","type":"text"}],"id":"runtime:old","role":"user"}"#;
    let original = messages::decode(old, "old".into()).unwrap();
    let wire = messages::stable_messages("", std::slice::from_ref(&original), "model").unwrap();
    let fixed = legacy_user_root(old, &wire[0]).unwrap();
    assert!(fixed.starts_with(br#"{"role":"user""#));
    assert!(std::str::from_utf8(&fixed).unwrap().contains(r"<user_query>\nhello\r\nworld"));
    assert_eq!(messages::decode(&fixed, "new".into()).unwrap(), original);
    assert!(legacy_user_root(&fixed, &wire[0]).is_none());
}

fn changed_system_root(roots: &RootFrontier, messages: &[Vec<u8>]) -> Option<Vec<u8>> {
    roots
        .ids
        .first()
        .zip(messages.first())
        .filter(|(current, message)| **current != BlobId::digest(message))
        .map(|(_, message)| message.clone())
}

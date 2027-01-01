//! Compiles Cursor requests and actions into provider-independent Run inputs.

mod action;
mod break_messages;
mod context;
mod images;
mod insert_messages;
mod model;
mod run;

pub use action::*;
pub(crate) use break_messages::{compile_injection, compile_user_message_action, RuntimeAction};
pub(crate) use model::subagent_kind;
pub use run::*;

/// 返回用户消息的稳定标识。
///
/// 新版客户端在重新提交时会省略 `message_id`；此时用消息内容派生标识，
/// 让同一次提交的重试映射到同一条消息，而不是整轮请求失败。
pub(crate) fn user_message_id(user: &crate::cursor::protocol::proto::agent::v1::UserMessage) -> String {
    if !user.message_id.is_empty() {
        return user.message_id.clone();
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    user.text.hash(&mut hasher);
    user.mode.hash(&mut hasher);
    user.rich_text.hash(&mut hasher);
    user.is_simulated_msg.unwrap_or(false).hash(&mut hasher);
    format!("cursor:generated:{:016x}", hasher.finish())
}

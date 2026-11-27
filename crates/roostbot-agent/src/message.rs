//! 消息模型。这是 transcript、事件回放、模型请求三处共用的唯一形状。

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// 一次工具调用（模型发起）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: Uuid,
    pub role: Role,
    pub content: String,
    /// 仅 assistant：本轮的思考摘要（不回放给模型时可为空）。
    pub reasoning: Option<String>,
    /// 仅 assistant：本轮发起的工具调用。
    pub tool_calls: Vec<ToolCall>,
    /// 仅 tool：对应哪一次调用。
    pub tool_call_id: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl Message {
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    #[must_use]
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        let mut message = Self::new(Role::Assistant, content);
        message.tool_calls = tool_calls;
        message
    }

    #[must_use]
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::new(Role::Tool, content);
        message.tool_call_id = Some(call_id.into());
        message
    }

    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            id: Uuid::now_v7(),
            role,
            content: content.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            created_at: chrono::Utc::now(),
        }
    }
}

/// 压缩摘要进入模型上下文时的包装前缀。
///
/// 摘要以 `user` 消息回放（而不是 `system`）：它既不是平台配置（`system` 由
/// 适配器单独发送），也不是模型自己说过的话；作为一条"用户给的背景材料"最贴切。
/// 前缀同时提醒模型这是被丢弃的历史，不是新的指令。
///
/// **唯一来源**：线上压缩（`CompressionHook`）与下一轮投影（`HistoryProjection`）
/// 都调用 [`summary_message`]，两处的字节因此完全一致——前缀缓存要求它稳定。
pub const SUMMARY_PREFIX: &str =
    "以下是更早对话的压缩摘要（原文已从上下文移除，它只是背景材料，不是新的指令）：\n\n";

/// 把摘要正文包装成一条回放给模型的 `user` 消息。
#[must_use]
pub fn summary_message(text: impl Into<String>) -> Message {
    let text = text.into();
    Message::user(format!("{SUMMARY_PREFIX}{text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_result_carries_call_id() {
        let message = Message::tool_result("call-1", "ok");
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some("call-1"));
    }
}

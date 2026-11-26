//! Thread / Turn / Item —— 线上对象模型。
//!
//! 取自 Codex（`app-server-protocol` 的三个核心原语）：
//! - **Thread** 一次对话，包含多个 turn；
//! - **Turn** 一次提问到一次回答，包含多个 item；
//! - **Item** 最小持久单元：用户消息、回复、推理、工具调用、工具结果……
//!
//! 为什么用 item 而不是"扁平事件流"：item 有**稳定 id 与生命周期**
//! （started → delta… → completed），前端可以按 id 做 upsert、做撤销、做局部重渲染，
//! 不用靠"事件顺序 + 自己拼状态"。

use roostbot_core::{RunId, ThreadId, TurnId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// item 的 id。由服务端生成，跨 turn 唯一。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(Uuid);

impl ItemId {
    #[must_use]
    pub fn now() -> Self {
        Self(Uuid::now_v7())
    }

    #[must_use]
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl std::fmt::Display for ItemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// item 的类别与载荷。
///
/// 加类型是**兼容**变更（旧前端忽略未知类型）；改已有类型的字段是破坏性变更。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    /// 用户输入。
    UserMessage { text: String },
    /// 助手可见回复（流式）。
    AgentMessage { text: String },
    /// 推理/思考摘要（不保证完整）。
    Reasoning { text: String },
    /// 模型发起的工具调用。
    ToolCall {
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    /// 工具结果（预览；完整内容在 transcript 里）。
    ToolResult {
        call_id: String,
        ok: bool,
        preview: String,
    },
    /// 需要人工确认。
    ApprovalRequest {
        reason: String,
        payload: serde_json::Value,
    },
    /// 计划 / 待办清单。每次更新整表替换（前端按 item id upsert）。
    Plan { steps: Vec<PlanStep> },
    /// 错误（回合级）。
    Error { message: String },
}

impl ItemKind {
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::UserMessage { .. } => "user_message",
            Self::AgentMessage { .. } => "agent_message",
            Self::Reasoning { .. } => "reasoning",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Plan { .. } => "plan",
            Self::ApprovalRequest { .. } => "approval_request",
            Self::Error { .. } => "error",
        }
    }

    /// 是否支持增量（只有文本类才 delta）。
    #[must_use]
    pub const fn is_streamable(&self) -> bool {
        matches!(self, Self::AgentMessage { .. } | Self::Reasoning { .. })
    }
}

/// 计划里的一步。对齐 Codex 的 `plan_tool.rs`：只有三态，没有优先级/负责人。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub step: String,
    pub status: PlanStepStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Started,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: ItemId,
    pub turn_id: TurnId,
    pub status: ItemStatus,
    #[serde(flatten)]
    pub kind: ItemKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    /// 线程内序号，从 1 开始。
    pub index: u32,
    pub status: TurnStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    pub title: Option<String>,
    /// 子代理线程的父线程。
    pub parent_thread_id: Option<ThreadId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_serializes_kind_inline() {
        let item = Item {
            id: ItemId::now(),
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            kind: ItemKind::AgentMessage { text: "hi".into() },
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["status"], "completed");
        assert_eq!(json["type"], "agent_message");
        assert_eq!(json["text"], "hi");
    }

    #[test]
    fn only_text_items_are_streamable() {
        assert!(
            ItemKind::AgentMessage {
                text: String::new()
            }
            .is_streamable()
        );
        assert!(
            ItemKind::Reasoning {
                text: String::new()
            }
            .is_streamable()
        );
        assert!(
            !ItemKind::UserMessage {
                text: String::new()
            }
            .is_streamable()
        );
        assert!(
            !ItemKind::ToolResult {
                call_id: String::new(),
                ok: true,
                preview: String::new()
            }
            .is_streamable()
        );
    }
}

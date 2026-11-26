//! 服务端 → 客户端的通知。
//!
//! 语义对齐 Codex 的 `item/started` / `item/completed` / `turn/*`，
//! 传输用 SSE（浏览器的 EventSource 直接可用），而不是 JSON-RPC over stdio。

use roostbot_core::{RunId, ThreadId, TurnId};
use serde::{Deserialize, Serialize};

use crate::item::{Item, TurnStatus};
use roostbot_core::ItemId;

/// 通知。序列化后是 `{"type": "...", ...}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notification {
    /// 回合开始。
    TurnStarted { turn_id: TurnId },
    /// 一个新的 item 出现（此时可能还没有内容）。
    ItemStarted { item: Item },
    /// 文本增量。只有 `is_streamable()` 的 item 会有。
    ItemDelta { item_id: ItemId, delta: String },
    /// item 内容被**更新**（同一个 id 整表替换）。
    ///
    /// 目前只用于 `plan`：模型每改一次计划就发一条，前端按 id upsert。
    ItemUpdated { item: Item },
    /// item 结束（含最终内容）。
    ItemCompleted { item: Item },
    /// 回合结束。每个 turn 恰好一个。
    TurnCompleted {
        turn_id: TurnId,
        status: TurnStatus,
        error: Option<String>,
    },
}

impl Notification {
    /// 线上事件名。改动即破坏性变更。
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::TurnStarted { .. } => "turn_started",
            Self::ItemStarted { .. } => "item_started",
            Self::ItemDelta { .. } => "item_delta",
            Self::ItemUpdated { .. } => "item_updated",
            Self::ItemCompleted { .. } => "item_completed",
            Self::TurnCompleted { .. } => "turn_completed",
        }
    }
}

/// 线上帧：通知 + 定位信息。游标用 `run:<run_id>#<seq>`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub run_id: RunId,
    pub thread_id: ThreadId,
    pub seq: u64,
    #[serde(flatten)]
    pub notification: Notification,
}

impl Frame {
    #[must_use]
    pub const fn new(
        run_id: RunId,
        thread_id: ThreadId,
        seq: u64,
        notification: Notification,
    ) -> Self {
        Self {
            run_id,
            thread_id,
            seq,
            notification,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{ItemKind, ItemStatus};

    #[test]
    fn notification_is_tagged_and_flattened_into_frame() {
        let item = Item {
            id: ItemId::now(),
            seq: None,
            turn_id: TurnId::now(),
            status: ItemStatus::Started,
            kind: ItemKind::AgentMessage {
                text: String::new(),
            },
        };
        let thread_id = ThreadId::now();
        let frame = Frame::new(
            RunId::now(),
            thread_id,
            3,
            Notification::ItemStarted { item },
        );
        let json = serde_json::to_value(&frame).unwrap();
        assert_eq!(json["seq"], 3);
        assert_eq!(json["type"], "item_started");
        assert_eq!(json["item"]["type"], "agent_message");
        // 往返一致
        let back: Frame = serde_json::from_value(json).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn turn_completed_carries_status() {
        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Cancelled,
            error: None,
        };
        assert_eq!(n.type_name(), "turn_completed");
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["status"], "cancelled");
    }
}

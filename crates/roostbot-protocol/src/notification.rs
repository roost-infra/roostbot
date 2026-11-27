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
    /// 收件箱消息被取走（T9：steering / queue / interrupt）。
    ///
    /// 这是"消息已收下 / 已进入上下文"的实时回执：`inbox_id` 与
    /// `POST …/messages` 202 响应里的 `inbox_id` 相同；steer 被取走时它同时是
    /// 落进历史的 `UserMessage` item id（前端可以按 id 去重）。
    ///
    /// 加变体是**兼容**变更：旧帧里没有这个类型，旧客户端按未知类型忽略。
    InboxSpliced {
        inbox_id: ItemId,
        /// `steer` / `queue` / `interrupt`。
        kind: String,
        /// `steered`（进了下一步上下文）/ `queued`（回合边界取走）/ `interrupted`。
        disposition: String,
    },
    /// 回合结束。每个 turn 恰好一个。
    TurnCompleted {
        turn_id: TurnId,
        status: TurnStatus,
        error: Option<String>,
        /// 本回合累计用量（含缓存读/写）。
        ///
        /// 旧帧没有这个字段（`serde(default)`）；客户端不能假设它一定存在。
        /// 缓存字段是前缀缓存是否命中的唯一证据，前端/计费都从这里看。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<roostbot_core::Usage>,
        /// 本回合前缀缓存命中率（`cache_read / input`，与 `Usage::cache_hit_ratio` 同源）。
        ///
        /// 派生字段：`usage` 已经带了分子分母，这里只是省掉客户端各算一遍。
        /// 旧帧没有它，`None` 表示未知（不是 0）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_hit_ratio: Option<f64>,
        /// 收件箱里还有一条 queued prompt，本回合结束后会**自动开新回合**
        /// （T9 回合边界）。旧帧没有这个字段（`serde(default)`）= `false`。
        #[serde(default)]
        next_turn_queued: bool,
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
            Self::InboxSpliced { .. } => "inbox_spliced",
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
    fn turn_completed_carries_status_and_cache_usage() {
        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Cancelled,
            error: None,
            usage: Some(roostbot_core::Usage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 64,
                cache_write_tokens: 8,
                estimated: false,
            }),
            cache_hit_ratio: Some(0.64),
            next_turn_queued: true,
        };
        assert_eq!(n.type_name(), "turn_completed");
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["status"], "cancelled");
        assert_eq!(json["usage"]["cache_read_tokens"], 64);
        assert_eq!(json["usage"]["cache_write_tokens"], 8);
        assert_eq!(json["cache_hit_ratio"], 0.64);
        assert_eq!(json["next_turn_queued"], true);

        // 旧帧没有 usage 字段，必须还能反序列化（`serde(default)`）。
        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "turn_completed",
            "turn_id": TurnId::now(),
            "status": "completed",
            "error": null,
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            Notification::TurnCompleted {
                usage: None,
                next_turn_queued: false,
                ..
            }
        ));
    }
}

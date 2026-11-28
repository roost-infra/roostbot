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
    ///
    /// `kind` 是这段增量所属 item 的类型名（与 [`crate::ItemKind::type_name`]
    /// 同源：`agent_message` / `reasoning`）。客户端据此区分"思考 vs 正文"，
    /// 不必再靠流上记住的 `item_started` 猜——乱序或重连后那个记忆会错。
    ///
    /// `serde(default)`：旧帧没有 `kind`（空串 = 未知），客户端按正文处理，
    /// 与加字段之前完全一致。
    ItemDelta {
        item_id: ItemId,
        delta: String,
        #[serde(default)]
        kind: String,
    },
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
        /// 被取走消息的正文。
        ///
        /// steer 时是用户刚发的原话（前端拿它画乐观行）；回合边界的
        /// `queued` 边界取走时是**空串**（正文由新回合自己的 user item 落库，
        /// 这里不重复）。旧帧没有这个字段（`serde(default)`）= 空串。
        #[serde(default)]
        text: String,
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
        /// 本回合的 token 汇总，与前端 `run_end.token_totals` 同形。
        ///
        /// **派生字段**：值全部来自 [`Self::usage`]，不另记一套计数（两套数字
        /// 迟早对不上）。`usage` 是给计费/缓存归因看的完整形状；这一个只回答
        /// "这一回合输入/输出各用了多少"，是前端关流时要收敛的那两个数。
        ///
        /// 旧帧没有它（`serde(default)`），`None` 表示未知（不是 0）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_totals: Option<TokenTotals>,
    },
}

/// 回合 token 汇总：`{input_tokens, output_tokens}`。
///
/// 字段名与前端 `ThreadTokenTotals`（`apps/web …/utils/api/messages.ts`）
/// 逐字一致；由 [`TokenTotals::from_usage`] 从 `Usage` 派生。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl TokenTotals {
    /// 从已有的 `Usage` 派生。`Usage` 是本回合唯一计数来源。
    #[must_use]
    pub const fn from_usage(usage: &roostbot_core::Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        }
    }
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
        let usage = roostbot_core::Usage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 64,
            cache_write_tokens: 8,
            estimated: false,
            ..roostbot_core::Usage::default()
        };
        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Cancelled,
            error: None,
            usage: Some(usage),
            cache_hit_ratio: Some(0.64),
            next_turn_queued: true,
            token_totals: Some(TokenTotals::from_usage(&usage)),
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
                token_totals: None,
                ..
            }
        ));
    }

    /// P1.5 #1：`item_delta.kind` 是 item 的类型名；旧帧（无 kind）读成空串。
    #[test]
    fn item_delta_kind_is_the_item_type_name() {
        let agent_message = Notification::ItemDelta {
            item_id: ItemId::now(),
            delta: "你好".to_owned(),
            kind: ItemKind::AgentMessage {
                text: String::new(),
            }
            .type_name()
            .to_owned(),
        };
        let json = serde_json::to_value(&agent_message).unwrap();
        assert_eq!(
            json["kind"], "agent_message",
            "正文增量的 kind 必须与 ItemKind::type_name() 一致"
        );

        let reasoning = Notification::ItemDelta {
            item_id: ItemId::now(),
            delta: "想一想".to_owned(),
            kind: ItemKind::Reasoning {
                text: String::new(),
            }
            .type_name()
            .to_owned(),
        };
        let json = serde_json::to_value(&reasoning).unwrap();
        assert_eq!(json["kind"], "reasoning");

        // 旧帧没有 kind：必须仍可反序列化，默认空串（= 未知，客户端按正文处理）。
        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "item_delta",
            "item_id": ItemId::now(),
            "delta": "旧",
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            Notification::ItemDelta { ref delta, ref kind, .. } if delta == "旧" && kind.is_empty()
        ));

        // 新帧往返一致。
        let back: Notification = serde_json::from_value(json).unwrap();
        assert_eq!(back, reasoning);
    }

    /// P1.5 #3：`inbox_spliced.text` 透传 steer 正文；queued 边界是空串；
    /// 旧帧（无 text）读成空串。
    #[test]
    fn inbox_spliced_text_round_trips_and_defaults_to_empty() {
        let steer = Notification::InboxSpliced {
            inbox_id: ItemId::now(),
            kind: "steer".to_owned(),
            disposition: "steered".to_owned(),
            text: "再去看看资产负债表".to_owned(),
        };
        let json = serde_json::to_value(&steer).unwrap();
        assert_eq!(json["text"], "再去看看资产负债表");
        assert_eq!(serde_json::from_value::<Notification>(json).unwrap(), steer);

        // queued 边界：引擎的事件里正文就是空串（正文由新回合的 user item 落）。
        let claimed = Notification::InboxSpliced {
            inbox_id: ItemId::now(),
            kind: "queue".to_owned(),
            disposition: "claimed".to_owned(),
            text: String::new(),
        };
        assert_eq!(serde_json::to_value(&claimed).unwrap()["text"], "");

        // 旧帧：没有 text 也能读。
        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "inbox_spliced",
            "inbox_id": ItemId::now(),
            "kind": "steer",
            "disposition": "steered",
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            Notification::InboxSpliced { ref text, .. } if text.is_empty()
        ));
    }

    /// P1.5 #4：`token_totals` 与 `usage` 同源（不是第二套计数），且可缺省。
    #[test]
    fn turn_completed_token_totals_mirror_usage() {
        let usage = roostbot_core::Usage {
            input_tokens: 1_200,
            output_tokens: 340,
            cache_read_tokens: 900,
            cache_write_tokens: 50,
            estimated: false,
            ..roostbot_core::Usage::default()
        };
        let totals = TokenTotals::from_usage(&usage);
        assert_eq!(totals.input_tokens, usage.input_tokens);
        assert_eq!(
            totals.output_tokens, usage.output_tokens,
            "汇总只能从 usage 派生，不能另算一套"
        );

        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Completed,
            error: None,
            usage: Some(usage),
            cache_hit_ratio: usage.cache_hit_ratio(),
            next_turn_queued: false,
            token_totals: Some(totals),
        };
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["token_totals"]["input_tokens"], 1_200);
        assert_eq!(json["token_totals"]["output_tokens"], 340);

        // 缺省（旧帧 / 未知用量）：字段不出现，读出来是 None。
        let bare: Notification = serde_json::from_value(serde_json::json!({
            "type": "turn_completed",
            "turn_id": TurnId::now(),
            "status": "completed",
            "error": null,
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            bare,
            Notification::TurnCompleted {
                token_totals: None,
                ..
            }
        ));
        let json = serde_json::to_value(&bare).unwrap();
        assert!(
            json.get("token_totals").is_none(),
            "未知用量不写字段（不是写 0）"
        );
    }
}

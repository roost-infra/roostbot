//! 事件与帧。
//!
//! 形状约束（迁移自 dsalpha 的线上契约）：
//! - 每个 SSE 帧带 `id`，游标格式为 `run:<run_id>#<seq>`；
//! - 帧体是 `{"run_id": …, "seq": …, "lane": …, "event": {"type": …, …}}`；
//! - `type` 用 snake_case，未知类型必须能被旧客户端忽略。

use roostbot_core::{RunId, ThreadId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 事件所属的通道。主回合与子代理分开，前端据此分流。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// 主回合。
    Root,
    /// 子代理 / 后台任务，携带其 task id。
    Task(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// 一个事件。序列化后是 `{"type": "...", ...}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    RunStart {
        thread_id: ThreadId,
        run_id: RunId,
    },
    /// 增量文本。
    TextDelta {
        text: String,
    },
    /// 思考/推理摘要（可空）。
    Reasoning {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        ok: bool,
        preview: String,
    },
    /// 需要人工确认：回合在此暂停，等 resume。
    Interrupt {
        reason: String,
        payload: serde_json::Value,
    },
    /// 终态。每个 run 必须恰好有一个。
    RunEnd {
        status: RunStatus,
        error: Option<String>,
    },
    /// 心跳。不进历史，只用于保持连接与判活。
    KeepAlive,
}

impl Event {
    /// 线上事件名（`event:` 行的值，也是 `type` 字段）。改动即破坏性变更。
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::RunStart { .. } => "run_start",
            Self::TextDelta { .. } => "text_delta",
            Self::Reasoning { .. } => "reasoning",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Interrupt { .. } => "interrupt",
            Self::RunEnd { .. } => "run_end",
            Self::KeepAlive => "keepalive",
        }
    }
}

/// 线上帧：事件 + 定位信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub run_id: RunId,
    pub seq: u64,
    pub lane: Lane,
    pub event: Event,
}

impl Frame {
    #[must_use]
    pub const fn new(run_id: RunId, seq: u64, lane: Lane, event: Event) -> Self {
        Self {
            run_id,
            seq,
            lane,
            event,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_is_tagged_by_type() {
        let json = serde_json::to_string(&Event::TextDelta { text: "hi".into() }).unwrap();
        assert_eq!(json, r#"{"type":"text_delta","text":"hi"}"#);
    }

    #[test]
    fn frame_round_trips() {
        let frame = Frame::new(
            RunId::now(),
            7,
            Lane::Root,
            Event::RunEnd {
                status: RunStatus::Completed,
                error: None,
            },
        );
        let json = serde_json::to_string(&frame).unwrap();
        let back: Frame = serde_json::from_str(&json).unwrap();
        assert_eq!(frame, back);
    }

    #[test]
    fn unknown_event_type_is_rejected_for_now() {
        // 预留：将来客户端需要忽略未知类型时改成 #[serde(other)] 的兜底变体。
        let err = serde_json::from_str::<Event>(r#"{"type":"nope"}"#);
        assert!(err.is_err());
    }
}

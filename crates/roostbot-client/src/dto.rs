//! 响应 DTO 与错误体。形状必须与 `docs/contracts/api-v1.md` 一致。

use roostbot_core::{RunId, ThreadId};
use serde::{Deserialize, Serialize};

/// 错误体：FastAPI 形状 `{"detail": "..."}`；detail 可能是字符串也可能是对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub detail: serde_json::Value,
}

impl ApiErrorBody {
    /// 尽量把 detail 变成可读文本（对象就序列化）。
    #[must_use]
    pub fn message(&self) -> String {
        match &self.detail {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HealthView {
    pub status: String,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
}

/// `POST .../messages` 的 202 响应（同时从 `Content-Location` 头取 run 地址）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TurnAccepted {
    pub run_id: RunId,
    pub thread_id: ThreadId,
    /// 绝对或相对路径，来自 `Content-Location`。
    #[serde(skip)]
    pub location: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RunView {
    pub run_id: RunId,
    pub thread_id: ThreadId,
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    /// 这个 run 服务的回合（`runs.turn_id`）。
    ///
    /// 取消流程拿它直接打 `POST …/turns/{turn_id}/interrupt`，不必先查最新回合。
    /// `serde(default)`：旧服务端没有这个字段 → `None`；run 刚准入、`TurnStarted`
    /// 还没落库时也是 `None`。
    #[serde(default)]
    pub turn_id: Option<roostbot_core::TurnId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_can_be_string_or_object() {
        let text = ApiErrorBody {
            detail: serde_json::json!("缺少 Bearer 凭据"),
        };
        assert_eq!(text.message(), "缺少 Bearer 凭据");

        let object = ApiErrorBody {
            detail: serde_json::json!({"code": "turn_in_progress", "turn_id": "x"}),
        };
        assert!(object.message().contains("turn_in_progress"));
    }

    #[test]
    fn turn_accepted_parses_run_and_thread() {
        let json = r#"{"run_id":"018f0000-0000-7000-8000-000000000000",
                       "thread_id":"018f0000-0000-7000-8000-000000000001",
                       "status":"running"}"#;
        let parsed: TurnAccepted = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed.thread_id.to_string(),
            "018f0000-0000-7000-8000-000000000001"
        );
        assert_eq!(parsed.location, None);
    }

    /// P1.5 #5：`GET /runs/{id}` 的 `turn_id` 可读；旧服务端没有这个字段也能读。
    #[test]
    fn run_view_carries_turn_id_when_present() {
        let json = r#"{"run_id":"018f0000-0000-7000-8000-000000000000",
                       "thread_id":"018f0000-0000-7000-8000-000000000001",
                       "status":"running",
                       "turn_id":"018f0000-0000-7000-8000-000000000002"}"#;
        let parsed: RunView = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed.turn_id.expect("新服务端必须带 turn_id").to_string(),
            "018f0000-0000-7000-8000-000000000002"
        );

        // 旧服务端 / 刚准入还没落 turn：字段缺失 → None（不是解析失败）。
        let old = r#"{"run_id":"018f0000-0000-7000-8000-000000000000",
                      "thread_id":"018f0000-0000-7000-8000-000000000001",
                      "status":"running"}"#;
        let parsed: RunView = serde_json::from_str(old).expect("旧响应应可读");
        assert_eq!(parsed.turn_id, None);
    }
}

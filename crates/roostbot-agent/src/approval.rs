//! 审批：**有 id 的请求-响应对**，可以并发多个，回答从存储/前端回来，且有超时。
//!
//! 参考 Codex `protocol/src/approvals.rs` 的形状。这里只有"契约"——
//! 真正的等待与浏览器作答在 `roostbot-api::approval_broker`（数据库是真相）。

use std::str::FromStr;

use roostbot_core::ActionKind;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// 超时不是"用户拒绝"，但 v1 仍按拒绝处理；`reason` 用这个常量，
/// 前端 item 上也能从 `deny` 里区分出 `timeout`（契约 §5）。
/// 取消（用户点了 Stop）带来的拒绝理由。审批等待被取消时用它区分"超时"。
pub const CANCELLED_REASON: &str = "cancelled";

pub const TIMEOUT_REASON: &str = "timeout";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ApprovalId(Uuid);

impl ApprovalId {
    #[must_use]
    pub fn now() -> Self {
        Self(Uuid::now_v7())
    }

    /// 从已有 UUID 构造（从数据库/路径参数读回来时用）。
    #[must_use]
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl FromStr for ApprovalId {
    type Err = uuid::Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Uuid::from_str(raw).map(Self)
    }
}

impl std::fmt::Display for ApprovalId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny {
        reason: String,
    },
    /// 本会话内同类动作不再询问。
    ApproveAlways,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: ApprovalId,
    /// 动作分类（`tool_approval` / `workspace_create` / …），见
    /// [`roostbot_core::ActionKind`] 与 `docs/design/permissions.md` §2。
    pub kind: ActionKind,
    /// 动作的机器可读标识（例如工具名、命令首词）。
    pub action: String,
    /// **真实**的 tool_call id（模型那次调用的 `tool_calls[*].id`）。
    ///
    /// 以前续跑用审批 id 冒充 call id，历史里模型的调用与审批对不上；
    /// 现在把它落进审批行，续跑按它物化 `ToolCall`/`ToolResult`。
    /// `None` = 非工具审批（用户打断 / 将来的结构动作），续跑回退到审批 id。
    pub tool_call_id: Option<String>,
    /// 为什么要问（给用户看的理由）。
    pub reason: String,
    /// 动作参数，供 UI 渲染。
    pub payload: serde_json::Value,
    /// 超时后自动按 Deny 处理（秒）。
    pub timeout_secs: u64,
}

/// 用户级**永久允许**（`user_preferences.payload` 的两个严格布尔键）。
///
/// 判定时机是**提出调用时一次**（[`crate::builtin::ApprovalGate`]）：命中就直接
/// `Continue`，不落审批行、不发 `ApprovalRequested`。作答后不会再读一次——
/// 续跑回合由 `ResumeCall` 明确执行/拒绝，不存在"重跑时设置变了"的窗口。
#[async_trait::async_trait]
pub trait ApprovalPreferences: Send + Sync + std::fmt::Debug {
    /// 该用户是否已永久允许这类动作。
    ///
    /// 读取失败 / 值不是 bool 都按 `false`（宁可多问一次，也不要默默放行）。
    async fn auto_approved(&self, user_id: &str, kind: ActionKind) -> bool;
}

#[derive(Debug, Error)]
pub enum ApprovalError {
    #[error("没有审批者在线: {0}")]
    NoApprover(String),
    #[error("审批超时: {0}")]
    Timeout(ApprovalId),
    #[error("审批通道不可用: {0}")]
    Unavailable(String),
}

/// 谁来收审批请求并给出决定。实现可以是"等前端 POST /answer"、"命令行提示"，或自动拒绝。
#[async_trait::async_trait]
pub trait ApprovalBroker: Send + Sync + std::fmt::Debug {
    /// **阻塞**等待一个决定。产品路径已经不再调用它（见 [`Self::open`]）：
    /// 回合挂在这里等 300 秒会把 run 槽位与准入一起占死。保留它是为了
    /// 命令行提示、脚本与"同步问一句"这类非 HTTP 宿主。
    async fn request(&self, request: ApprovalRequest) -> Result<ApprovalDecision, ApprovalError>;

    /// 把一条审批**落成待决**并立刻返回（终态中断路径，契约 `approvals.md` §5）。
    ///
    /// 语义：调用方（[`crate::builtin::ApprovalGate`]）随后就返回
    /// `Flow::Interrupt`，让回合**立刻**以 `Interrupted` 收尾；决定由
    /// `POST /approvals/{id}/answer` 在**另一个回合**里带来（续跑）。
    ///
    /// 默认实现是 no-op：没有持久化的宿主（`DenyAllBroker` 等）不落行。
    /// 落不了行时**不要**返回 `Ok`：前端会看到一张永远答不了的卡片，
    /// 调用方按 `Err` 收尾（宁可停止回合，也不要留一个悬空审批）。
    async fn open(&self, _request: &ApprovalRequest) -> Result<(), ApprovalError> {
        Ok(())
    }

    /// 该动作是否已被**线程级规则**永久放行（`approval_rules`）。
    ///
    /// [`crate::builtin::ApprovalGate`] 在发 `ApprovalRequested` **之前**调用它：
    /// 命中就不打扰用户，也不产生一条"问了又立刻通过"的假 item。
    ///
    /// 默认 `false`：没有规则表的实现（如 [`DenyAllBroker`]）永远要问。
    /// 查询失败也按 `false` 处理——宁可多问一次，也不要默默放行。
    async fn is_preapproved(&self, _action: &str) -> bool {
        false
    }
}

/// 默认实现：一律拒绝。**没有审批者时宁可拒绝，也不要默默放行。**
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllBroker;

#[async_trait::async_trait]
impl ApprovalBroker for DenyAllBroker {
    async fn request(&self, _request: ApprovalRequest) -> Result<ApprovalDecision, ApprovalError> {
        Ok(ApprovalDecision::Deny {
            reason: "未配置审批者，默认拒绝".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            id: ApprovalId::now(),
            kind: ActionKind::ToolApproval,
            action: "place_order".to_owned(),
            tool_call_id: Some("call_00_order".to_owned()),
            reason: "下单需要确认".to_owned(),
            payload: serde_json::json!({"symbol": "AAPL"}),
            timeout_secs: 300,
        }
    }

    #[tokio::test]
    async fn deny_all_is_the_safe_default() {
        let decision = DenyAllBroker.request(request()).await.unwrap();
        assert!(matches!(decision, ApprovalDecision::Deny { .. }));
    }

    #[test]
    fn decision_serializes_with_tag() {
        let json = serde_json::to_value(ApprovalDecision::Deny {
            reason: "no".to_owned(),
        })
        .unwrap();
        assert_eq!(json["decision"], "deny");
        assert_eq!(json["reason"], "no");

        let json = serde_json::to_value(ApprovalDecision::Approve).unwrap();
        assert_eq!(json["decision"], "approve");
    }

    #[test]
    fn ids_are_unique() {
        assert_ne!(ApprovalId::now(), ApprovalId::now());
    }
}

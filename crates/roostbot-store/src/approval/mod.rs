//! 审批存储：待决请求 + 线程级放行规则（迁移 `0008_approvals.sql`）。
//!
//! 与 [`crate::ThreadStore`] 一样是**存储中立 trait**：实现见
//! [`crate::MemoryApprovalStore`] 与 [`crate::PgApprovalStore`]。
//!
//! 三条边界（`docs/contracts/approvals.md`）：
//! - 待决与作答是**有 id 的请求-响应对**，不是 SSE 通道：答案落库，跨实例可见；
//! - 只有 `pending` 能被作答（CAS），过期由时间戳与 worker 清扫共同保证；
//! - `approve_always` 的作用域是**线程**（`approval_rules(thread_id, tool)`），
//!   换线程 = 换上下文，不跟着人走。
//!
//! 时间戳统一 RFC 3339（UTC，毫秒，`Z`），与其它存储一致。
pub mod memory;
pub mod pg;

pub use memory::MemoryApprovalStore;
pub use pg::PgApprovalStore;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::{ActionKind, ItemId, RunId, ThreadId, TurnId};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// 审批状态。与数据库 `approvals.status` 的取值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Expired,
}

impl ApprovalStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "denied" => Some(Self::Denied),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApprovalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 作答内容。**只有三个合法值**（`approve` / `deny` / `approve_always`）。
///
/// 超时不是"作答"，是状态迁移（`expired` + `decision = "timeout"`），
/// 所以不在这里——否则会诱使调用方用 `Deny` 表达超时，复盘时分不清
/// "用户拒绝了"与"用户没在看"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approve,
    Deny,
    ApproveAlways,
}

impl ApprovalDecision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Deny => "deny",
            Self::ApproveAlways => "approve_always",
        }
    }

    /// 只接受契约 §3 的三个值；其余一律 `None`（由 API 翻成 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "approve" => Some(Self::Approve),
            "deny" => Some(Self::Deny),
            "approve_always" => Some(Self::ApproveAlways),
            _ => None,
        }
    }

    /// 作答后的审批状态。`approve_always` 与 `approve` 都是 `approved`，
    /// 区别体现在 `decision` 列与 `approval_rules`。
    #[must_use]
    pub const fn status(self) -> ApprovalStatus {
        match self {
            Self::Approve | Self::ApproveAlways => ApprovalStatus::Approved,
            Self::Deny => ApprovalStatus::Denied,
        }
    }
}

/// 建一条待决审批的输入（状态/时间戳由存储与数据库决定）。
#[derive(Debug, Clone)]
pub struct NewApproval {
    pub id: Uuid,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    /// 对应的 `approval_request` item。与审批 id 相同（见 `roostbot-wire` 的不变量）。
    pub item_id: ItemId,
    pub tool: String,
    /// 动作分类（迁移 0037 的 `action_kind`，缺省 `tool_approval`）。
    pub action_kind: ActionKind,
    /// 模型那次调用的**真实** tool_call id（续跑按它物化调用；旧行可为空）。
    pub tool_call_id: Option<String>,
    pub arguments: serde_json::Value,
    pub risk: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// 一条审批（读出来的事实）。
#[derive(Debug, Clone, PartialEq)]
pub struct Approval {
    pub id: Uuid,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub item_id: ItemId,
    pub tool: String,
    /// 动作分类（`tool_approval` / `workspace_create` / …）。
    pub action_kind: ActionKind,
    /// 真实 tool_call id（旧行 / 非工具审批为 `None`）。
    pub tool_call_id: Option<String>,
    pub arguments: serde_json::Value,
    pub risk: Option<String>,
    pub status: ApprovalStatus,
    /// `approve` / `deny` / `approve_always` / `timeout` / `cancelled`；待决时为 `None`。
    pub decision: Option<String>,
    /// 用户作答时填的理由（拒绝理由，≤500 字）；审计字段，终态行保留。
    pub decision_message: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<String>,
    pub expires_at: String,
    pub created_at: String,
    /// 订单类 keyed 动作的 attempt id（v1 留空）。
    pub attempt_id: Option<Uuid>,
}

impl Approval {
    /// 是否已经不能作答（已决或已过期）。
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        !matches!(self.status, ApprovalStatus::Pending)
    }
}

#[derive(Debug, Error)]
pub enum ApprovalStoreError {
    #[error("审批不存在: {0}")]
    NotFound(Uuid),
    #[error("审批存储不可用: {0}")]
    Unavailable(String),
    #[error("审批状态冲突: {0}")]
    Conflict(String),
}

/// 审批与放行规则的存储接口。
#[async_trait]
pub trait ApprovalStore: Send + Sync + std::fmt::Debug {
    /// 建一条待决审批。同一个 `item_id` 已有 pending 时返回
    /// [`ApprovalStoreError::Conflict`]（数据库靠部分唯一索引保证）。
    async fn create_pending(&self, new: NewApproval) -> Result<Approval, ApprovalStoreError>;

    async fn get(&self, id: Uuid) -> Result<Option<Approval>, ApprovalStoreError>;

    /// 线程的待决审批，按创建时间升序。
    async fn list_pending(&self, thread_id: ThreadId) -> Result<Vec<Approval>, ApprovalStoreError>;

    /// CAS 作答：只有 `pending` 且未过期的行能被改，返回是否赢。
    ///
    /// `message` 是用户填的拒绝理由（≤500 字），落 `decision_message`；同意时
    /// 一般为 `None`。它是**审计字段**：终态行保留，`/answer` 与 item 的
    /// `message` 都从这里读。
    ///
    /// 输掉不代表错误——调用方重新读一次，把最终状态翻成 409 的对象 detail。
    async fn decide(
        &self,
        id: Uuid,
        decision: ApprovalDecision,
        by: &str,
        message: Option<&str>,
    ) -> Result<bool, ApprovalStoreError>;

    /// 把 `expires_at <= now` 的 pending 标成 `expired`（`decision = "timeout"`）。
    ///
    /// **幂等**：多副本 worker 同时跑也不会重复计入错误；返回本次改动行数。
    async fn expire_overdue(&self, now: DateTime<Utc>) -> Result<usize, ApprovalStoreError>;

    /// 写线程级放行规则（幂等；已存在时保留原创建者）。
    async fn add_rule(
        &self,
        thread_id: ThreadId,
        tool: &str,
        by: &str,
    ) -> Result<(), ApprovalStoreError>;

    async fn has_rule(&self, thread_id: ThreadId, tool: &str) -> Result<bool, ApprovalStoreError>;
}

/// 统一的 RFC 3339 时间戳（UTC，毫秒，`Z`）。
///
/// 存储层内部比较字符串也依赖这个固定形状（同格式下字典序 = 时间序）。
pub(crate) fn now_rfc3339() -> String {
    rfc3339(Utc::now())
}

/// `DateTime` → RFC 3339（UTC，毫秒，`Z`）。
#[must_use]
pub fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 数据库里的 `status` / `decision` 字符串 → 领域枚举。
pub(crate) fn parse_status(raw: &str) -> Result<ApprovalStatus, ApprovalStoreError> {
    ApprovalStatus::parse(raw)
        .ok_or_else(|| ApprovalStoreError::Unavailable(format!("数据库里的审批状态非法: {raw}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_round_trips_and_maps_to_status() {
        for decision in [
            ApprovalDecision::Approve,
            ApprovalDecision::Deny,
            ApprovalDecision::ApproveAlways,
        ] {
            assert_eq!(ApprovalDecision::parse(decision.as_str()), Some(decision));
        }
        assert_eq!(ApprovalDecision::parse("timeout"), None, "超时不是作答");
        assert_eq!(
            ApprovalDecision::ApproveAlways.status(),
            ApprovalStatus::Approved
        );
        assert_eq!(ApprovalDecision::Deny.status(), ApprovalStatus::Denied);
    }

    #[test]
    fn status_round_trips_through_db_strings() {
        for status in [
            ApprovalStatus::Pending,
            ApprovalStatus::Approved,
            ApprovalStatus::Denied,
            ApprovalStatus::Expired,
        ] {
            assert_eq!(ApprovalStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(ApprovalStatus::parse("approved-ish"), None);
    }

    #[test]
    fn timestamps_are_lexicographically_ordered() {
        // 内存实现用字符串比较判断过期，形状必须固定。
        let earlier = rfc3339(DateTime::from_timestamp(0, 0).unwrap());
        let later = rfc3339(DateTime::from_timestamp(1_000, 0).unwrap());
        assert_eq!(earlier, "1970-01-01T00:00:00.000Z");
        assert!(earlier < later);
    }
}

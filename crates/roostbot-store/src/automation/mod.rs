//! 自动化存储：定时把一条 prompt 发进已有线程（迁移 `0011_automations.sql`）。
//!
//! 与其它 store 一样是**存储中立 trait**：实现见 [`MemoryAutomationStore`] 与
//! [`PgAutomationStore`]。三条边界：
//!
//! - **调度权威在数据库**：到期认领用 `next_run_at <= now` + `for update skip locked`，
//!   进程里不放定时器；
//! - **触发只排队**：`claim_due` / `trigger` 只写 `automation_executions` 与 `jobs`
//!   （`kind = automation_fire`），回合由 worker 消费时再起；
//! - **熔断在行上**：连续失败达到阈值时同一条 update 写 `enabled = false` 与
//!   `next_run_at = null`，并把原因留在 `last_error`。
//!
//! 时间戳统一 RFC 3339（UTC，毫秒，`Z`），与其它存储一致。

pub mod cron;
pub mod memory;
pub mod pg;

pub use cron::{CronError, CronSchedule};
pub use memory::MemoryAutomationStore;
pub use pg::PgAutomationStore;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// 连续失败达到这个次数就自动停用（批次 07 §4 的熔断）。
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// 目标类型。v1 只支持 `thread`；`bot` 留字段与白名单，但路由层回 400。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Thread,
    Bot,
}

impl TargetKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Bot => "bot",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "thread" => Some(Self::Thread),
            "bot" => Some(Self::Bot),
            _ => None,
        }
    }
}

impl std::fmt::Display for TargetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 投递方式。v1 只有 `thread`：触发 = 往目标线程发一条 prompt。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Thread,
}

impl Delivery {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Thread => "thread",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "thread" => Some(Self::Thread),
            _ => None,
        }
    }
}

impl std::fmt::Display for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 执行记录状态。与数据库 `automation_executions.status` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    /// 已认领/已手动触发，等待 worker 消费。
    Pending,
    /// 回合已起跑。
    Fired,
    /// 触发时自动化已停用，未执行。
    Skipped,
    /// 用户忽略（多半是看过了执行结果）。
    Dismissed,
    /// 触发失败；连续失败会累计到熔断。
    Failed,
}

impl ExecutionStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Fired => "fired",
            Self::Skipped => "skipped",
            Self::Dismissed => "dismissed",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "fired" => Some(Self::Fired),
            "skipped" => Some(Self::Skipped),
            "dismissed" => Some(Self::Dismissed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

impl std::fmt::Display for ExecutionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 触发来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTrigger {
    Scheduled,
    Manual,
}

impl ExecutionTrigger {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "scheduled" => Some(Self::Scheduled),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

impl std::fmt::Display for ExecutionTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一条自动化（读模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Automation {
    pub id: Uuid,
    pub user_id: String,
    pub target_kind: TargetKind,
    pub target_id: Uuid,
    pub cron: String,
    pub prompt: String,
    pub delivery: Delivery,
    pub enabled: bool,
    /// RFC 3339；暂停或熔断后为 `None`。
    pub next_run_at: Option<String>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub created_at: String,
    pub updated_at: String,
}

/// 建一条自动化的输入。`next_run_at` 由调用方按 cron 算好。
#[derive(Debug, Clone)]
pub struct NewAutomation {
    pub id: Uuid,
    pub user_id: String,
    pub target_kind: TargetKind,
    pub target_id: Uuid,
    pub cron: String,
    pub prompt: String,
    pub delivery: Delivery,
    pub enabled: bool,
    /// 暂停创建时为 `None`（有 cron 但当前不排程）。
    pub next_run_at: Option<DateTime<Utc>>,
}

/// 部分更新；`None` = 该字段不动。
#[derive(Debug, Clone, Default)]
pub struct AutomationPatch {
    pub cron: Option<String>,
    pub prompt: Option<String>,
    pub target_id: Option<Uuid>,
    pub delivery: Option<Delivery>,
    pub enabled: Option<bool>,
}

/// 一条执行记录（读模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationExecution {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub status: ExecutionStatus,
    pub trigger_kind: ExecutionTrigger,
    pub scheduled_for: String,
    pub run_id: Option<Uuid>,
    pub error: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

/// 一次到期认领的结果：自动化 + 刚插的执行记录。
#[derive(Debug, Clone)]
pub struct ClaimedAutomation {
    pub automation: Automation,
    pub execution: AutomationExecution,
}

/// `jobs` 里 `kind = automation_fire` 的载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationFireJob {
    pub automation_id: Uuid,
    pub execution_id: Uuid,
    /// 手动触发不受 `enabled` 限制；定时触发在消费时若已停用则跳过。
    #[serde(default)]
    pub manual: bool,
}

/// 自动化存储的错误。归属失败在 API 层翻成 404，不在这里区分。
#[derive(Debug, Error)]
pub enum AutomationStoreError {
    #[error("自动化不存在: {0}")]
    NotFound(Uuid),
    #[error("cron 非法: {0}")]
    InvalidCron(String),
    #[error("存储不可用: {0}")]
    Unavailable(String),
}

impl AutomationStoreError {
    pub(crate) fn unavailable(err: &sqlx::Error) -> Self {
        Self::Unavailable(err.to_string())
    }
}

/// 自动化存储接口。
#[async_trait]
pub trait AutomationStore: Send + Sync + std::fmt::Debug {
    async fn create(&self, new: NewAutomation) -> Result<Automation, AutomationStoreError>;
    async fn get(&self, id: Uuid) -> Result<Option<Automation>, AutomationStoreError>;
    /// 只返回该用户的（归属过滤在存储层做）。
    async fn list(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<Automation>, AutomationStoreError>;
    /// 部分更新；`None` = 不存在或不属于该用户。
    async fn update(
        &self,
        id: Uuid,
        user_id: &str,
        patch: AutomationPatch,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError>;
    async fn delete(&self, id: Uuid, user_id: &str) -> Result<bool, AutomationStoreError>;
    /// 暂停/恢复。恢复时按当前时刻重算 `next_run_at`；暂停时清空。
    async fn set_enabled(
        &self,
        id: Uuid,
        user_id: &str,
        enabled: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError>;

    /// 认领到期自动化：推进 `next_run_at`、插执行记录、排 `automation_fire`。
    ///
    /// 实现必须让并发调用者**只有一个拿到同一条**（PG 用 SKIP LOCKED，
    /// 内存实现用单锁模拟 CAS）。
    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ClaimedAutomation>, AutomationStoreError>;

    /// 手动触发：插执行记录 + 排 job，**不动** `next_run_at`。
    async fn trigger(
        &self,
        automation_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<AutomationExecution, AutomationStoreError>;

    /// 成功：清零连续失败，执行记录标 fired。
    async fn record_success(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
    ) -> Result<(), AutomationStoreError>;

    /// 失败：+1；达到阈值自动停用。返回更新后的自动化（据此判断是否刚熔断）。
    async fn record_failure(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        max_failures: u32,
        now: DateTime<Utc>,
    ) -> Result<Automation, AutomationStoreError>;

    async fn get_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError>;
    async fn list_executions(
        &self,
        automation_id: Uuid,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError>;
    /// 用户维度（跨自动化）。
    async fn list_user_executions(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError>;

    /// 把执行记录标成 skipped / dismissed；已是终态时原样返回（幂等）。
    async fn resolve_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        status: ExecutionStatus,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError>;

    async fn delivery_default(&self, user_id: &str) -> Result<Delivery, AutomationStoreError>;
    async fn set_delivery_default(
        &self,
        user_id: &str,
        delivery: Delivery,
    ) -> Result<(), AutomationStoreError>;
}

pub(crate) fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn now_rfc3339() -> String {
    rfc3339(Utc::now())
}

/// 解析存储里的 RFC 3339；格式坏掉按"没有下一次"处理，不让一行脏数据卡住调度。
pub(crate) fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// 认领时重新解析 cron；失败说明写入时绕过了校验（例如手改库）。
pub(crate) fn next_run_for(
    cron: &str,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, CronError> {
    let schedule = CronSchedule::parse(cron)?;
    Ok(schedule.next_after(now))
}

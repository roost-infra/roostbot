//! 自动化存储：数据模型 + 调度 + 执行记录（迁移 `0011` / `0036`）。
//!
//! 对齐 dsalpha 的自动化语义（`dsalpha/src/server/models/automation.py`）：
//!
//! - **调度权威在数据库**：到期认领用 `next_run_at <= now` + `for update skip locked`，
//!   进程里不放定时器；
//! - **触发只排队**：`claim_due` / `trigger` 只写 `automation_executions` 与 `jobs`
//!   （`kind = automation_fire`），回合由 worker 消费时再起；
//! - **cron 带 IANA 时区**：`next_run_at` 按当地时钟换算成 UTC（chrono-tz），
//!   `once` 触发后置 `NULL`，`price` 没有排程（由 `price_monitor_tick` 评估）；
//! - **熔断在行上**：连续失败达到 `max_failures` 时同一条 update 写
//!   `enabled = false`、`next_run_at = null` 与 `disable_reason = 'max_failures'`；
//! - **线程忙不是失败**：执行记录进 `waiting`，由 worker 的 job 轮询等待；
//!   已有更早的 waiting 时后来者 `skipped`（`skip_reason = thread_busy`）。
//!
//! 时间戳统一 RFC 3339（UTC，毫秒，`Z`），与其它存储一致。

pub mod cron;
pub mod memory;
pub mod pg;

pub use cron::{
    CronError, CronSchedule, local_date, next_run_in_timezone, parse_timezone, timezone_is_valid,
};
pub use memory::MemoryAutomationStore;
pub use pg::PgAutomationStore;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// 执行等待线程空出来的上限（dsalpha `_WAIT_CAP_SECONDS`）。
pub const WAIT_CAP: TimeDelta = TimeDelta::minutes(30);

/// 心跳超过这个时长的未结算执行算 abandoned（dsalpha `ABANDONED_AFTER_SECONDS`）。
pub const ABANDONED_AFTER: TimeDelta = TimeDelta::minutes(5);

/// 触发类型。`connector` 明确不做（API 回 400 `unsupported_trigger`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerType {
    Cron,
    Once,
    Price,
}

impl TriggerType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cron => "cron",
            Self::Once => "once",
            Self::Price => "price",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "cron" => Some(Self::Cron),
            "once" => Some(Self::Once),
            "price" => Some(Self::Price),
            _ => None,
        }
    }

    /// 只有 cron / once 有 `next_run_at`，会被调度器认领。
    #[must_use]
    pub const fn is_scheduled(self) -> bool {
        matches!(self, Self::Cron | Self::Once)
    }
}

impl std::fmt::Display for TriggerType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 线程策略：`new` 每次触发新建线程；`continue` 复用 pin 住的
/// `conversation_thread_id`（旧行回填为 continue，保持旧行为）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStrategy {
    New,
    Continue,
}

impl ThreadStrategy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Continue => "continue",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "new" => Some(Self::New),
            "continue" => Some(Self::Continue),
            _ => None,
        }
    }
}

impl std::fmt::Display for ThreadStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 自动化在响应里的状态。数据库只有 `enabled` + `disable_reason`，
/// 其余状态按语义派生（见 [`Automation::status`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationStatus {
    Active,
    Paused,
    Completed,
    Disabled,
    Executing,
}

impl AutomationStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Disabled => "disabled",
            Self::Executing => "executing",
        }
    }
}

impl std::fmt::Display for AutomationStatus {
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
    /// 目标线程有 running 回合，排队等空。
    Waiting,
    /// 回合已起跑。
    Running,
    /// 回合已接受并投递到线程。
    Completed,
    Failed,
    /// 预留：超时（v1 没有独立的超时路径）。
    Timeout,
    /// 未执行：线程一直忙、被用户跳过、被暂停/删除，或服务重启打断。
    Skipped,
}

impl ExecutionStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::Skipped => "skipped",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "waiting" => Some(Self::Waiting),
            "running" | "fired" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "timeout" => Some(Self::Timeout),
            "skipped" | "dismissed" => Some(Self::Skipped),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Timeout | Self::Skipped
        )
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
    pub name: String,
    pub description: Option<String>,
    pub trigger_type: TriggerType,
    pub cron_expression: Option<String>,
    pub timezone: String,
    pub trigger_config: Option<Value>,
    /// RFC 3339；`once` 触发后、暂停或熔断后为 `None`。
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub instruction: String,
    pub workspace_id: Option<Uuid>,
    pub llm_model: Option<String>,
    pub bot_id: Option<Uuid>,
    pub thread_strategy: ThreadStrategy,
    pub conversation_thread_id: Option<Uuid>,
    pub enabled: bool,
    pub max_failures: u32,
    pub consecutive_failures: u32,
    pub disable_reason: Option<String>,
    pub delivery_config: Option<Value>,
    pub metadata: Option<Value>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Automation {
    /// 响应里的 `status`。
    ///
    /// `executing` 需要读执行记录，列表里由 API 层按 `last_execution` 覆盖；
    /// 这里只表达行本身能确定的状态。
    #[must_use]
    pub fn status(&self) -> AutomationStatus {
        if !self.enabled {
            if self.disable_reason.as_deref() == Some("max_failures") {
                AutomationStatus::Disabled
            } else {
                AutomationStatus::Paused
            }
        } else if self.trigger_type == TriggerType::Once && self.next_run_at.is_none() {
            AutomationStatus::Completed
        } else {
            AutomationStatus::Active
        }
    }
}

/// 建一条自动化的输入。`next_run_at` 由调用方按 trigger + 时区算好。
#[derive(Debug, Clone)]
pub struct NewAutomation {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub description: Option<String>,
    pub trigger_type: TriggerType,
    pub cron_expression: Option<String>,
    pub timezone: String,
    pub trigger_config: Option<Value>,
    /// 暂停创建时为 `None`；`price` 恒为 `None`。
    pub next_run_at: Option<DateTime<Utc>>,
    pub instruction: String,
    pub workspace_id: Option<Uuid>,
    pub llm_model: Option<String>,
    pub bot_id: Option<Uuid>,
    pub thread_strategy: ThreadStrategy,
    pub conversation_thread_id: Option<Uuid>,
    pub enabled: bool,
    pub max_failures: u32,
    pub delivery_config: Option<Value>,
    pub metadata: Option<Value>,
}

/// `next_run_at` 的更新方式。
///
/// 与数据库仓储的三态一一对应：暂停要清空、编辑其它字段要保留、
/// 改 cron / 恢复要重算。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NextRunUpdate {
    #[default]
    Keep,
    Clear,
    Set(DateTime<Utc>),
    /// 按当前 `trigger_type` / `cron_expression` / `timezone` 重算。
    Recompute,
}

/// 部分更新；`None` = 该字段不动。
#[derive(Debug, Clone, Default)]
pub struct AutomationPatch {
    pub name: Option<String>,
    pub description: Option<String>,
    pub cron_expression: Option<String>,
    pub timezone: Option<String>,
    pub trigger_config: Option<Value>,
    pub instruction: Option<String>,
    pub workspace_id: Option<Uuid>,
    pub llm_model: Option<String>,
    pub bot_id: Option<Uuid>,
    pub thread_strategy: Option<ThreadStrategy>,
    pub conversation_thread_id: Option<Uuid>,
    pub max_failures: Option<u32>,
    pub delivery_config: Option<Value>,
    pub metadata: Option<Value>,
    pub enabled: Option<bool>,
    pub next_run: NextRunUpdate,
}

/// 一条执行记录（读模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationExecution {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub status: ExecutionStatus,
    pub trigger_kind: ExecutionTrigger,
    pub scheduled_for: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub run_id: Option<Uuid>,
    pub error_message: Option<String>,
    pub skip_reason: Option<String>,
    pub failure_reason: Option<String>,
    pub delivery_result: Option<Value>,
    pub conversation_thread_id: Option<Uuid>,
    pub created_at: String,
    pub dismissed_at: Option<String>,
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
    /// `cron` 按行上的时区算下一次；`once` 认领后 `next_run_at = NULL`。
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

    /// 补一条尚未排 job 的 pending 执行记录。
    ///
    /// 价格命中在 tick 里直接 `execute_fire(..., None, false)`，不走调度器认领。
    /// 起回合仍要有一行可结算，所以执行器在这里补记录；调用方马上就执行，
    /// 不再另排一条 fire job。去重仍看 `metadata.price_monitor`，不读这行。
    async fn open_execution(
        &self,
        automation_id: Uuid,
        trigger: ExecutionTrigger,
        now: DateTime<Utc>,
    ) -> Result<AutomationExecution, AutomationStoreError>;

    /// `pending`/`waiting` → `running` 的 CAS。返回是否赢下这次转换。
    async fn mark_running(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError>;

    /// 目标线程忙：`pending`/`running` → `waiting`，记下等的是哪条线程。
    async fn mark_waiting(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError>;

    /// 心跳：worker 每次碰到一条未结算的执行就续一次。
    async fn touch_execution(
        &self,
        execution_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError>;

    /// 同一条自动化里是否有更早的 waiting（有则后来者应 skip）。
    async fn has_earlier_waiting_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<bool, AutomationStoreError>;

    /// 把 waiting 结算成 skipped（线程一直忙 / 被暂停删除 / 重启打断）。
    async fn settle_skipped(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        skip_reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError>;

    /// 成功：清零连续失败、写 `last_run_at`，执行记录 completed。
    async fn record_success(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
        thread_id: Uuid,
        delivery_result: Value,
        now: DateTime<Utc>,
    ) -> Result<(), AutomationStoreError>;

    /// 失败：+1；达到该行 `max_failures` 时自动停用并写 `disable_reason`。
    /// 返回更新后的自动化（据此判断是否刚熔断）。
    async fn record_failure(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        failure_reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError>;

    /// 写回 continue 策略 pin 的线程。
    async fn set_conversation_thread(
        &self,
        automation_id: Uuid,
        thread_id: Uuid,
    ) -> Result<(), AutomationStoreError>;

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
    /// 列表行上的 `last_execution`。
    async fn last_execution(
        &self,
        automation_id: Uuid,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError>;

    /// 用户跳过：pending/waiting → skipped，`skip_reason = user`（幂等）。
    async fn skip_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError>;

    /// 用户忽略一次失败：写 `dismissed_at`，失败状态保留（前端据此离开
    /// Needs attention）。pending/waiting 的行顺手结算成 skipped(user)。
    async fn dismiss_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError>;

    /// worker 启动/清扫：心跳超时仍未结算的执行标失败 + `failure_reason=interrupted`。
    /// 返回被结算的 `(automation_id, execution_id)`。
    async fn settle_abandoned(
        &self,
        now: DateTime<Utc>,
        idle: TimeDelta,
    ) -> Result<Vec<(Uuid, Uuid)>, AutomationStoreError>;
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

/// 按自动化当前的行算下一次触发。
///
/// `price` 没有排程；`once` 不自动重排（由调用方显式 `Set`/`Clear`）。
pub(crate) fn computed_next_run(
    automation: &Automation,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, CronError> {
    match automation.trigger_type {
        TriggerType::Cron => {
            let cron = automation.cron_expression.as_deref().unwrap_or_default();
            next_run_in_timezone(cron, &automation.timezone, now)
        }
        TriggerType::Once | TriggerType::Price => Ok(None),
    }
}

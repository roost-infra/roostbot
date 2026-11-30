//! Workflow 存储（迁移 `0091_workflows.sql`，issue #180）。
//!
//! 两个事实来源：
//! - `workflows`：用户保存的 JSON 定义（内置定义不落库，由 API 层从资产加载）；
//! - `workflow_runs` / `workflow_run_steps`：运行与步骤账本。
//!
//! 并发原语：
//! - `unique (owner_id, name)`：同名并发保存只有一个成功；
//! - `update ... where version = $expected`：乐观并发（agent 的 UpdateWorkflow）；
//! - `claim_run` / `finish_run` / `cancel_run` 都是 CAS：worker 重复消费、
//!   API 与 worker 并发取消都不会互相覆盖终态。

pub mod memory;
pub mod pg;

pub use memory::MemoryWorkflowStore;
pub use pg::PgWorkflowStore;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// 定义来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowSource {
    Builtin,
    User,
}

impl WorkflowSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "builtin" => Some(Self::Builtin),
            "user" => Some(Self::User),
            _ => None,
        }
    }
}

/// 一行用户 workflow。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowRecord {
    pub id: Uuid,
    pub owner_id: String,
    pub org_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub source: WorkflowSource,
    pub definition: Value,
    pub definition_hash: String,
    pub version: i64,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// run 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl WorkflowRunStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// 一次 run。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowRun {
    pub id: Uuid,
    pub workflow_id: Option<Uuid>,
    pub name: String,
    pub owner_id: String,
    pub org_id: Option<Uuid>,
    pub thread_id: Uuid,
    pub parent_run_id: Option<Uuid>,
    pub status: WorkflowRunStatus,
    pub params: Value,
    pub result_ref: Option<String>,
    pub error: Option<String>,
    pub tokens: Option<Value>,
    pub current_step: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub created_at: String,
}

/// 新建 run 的输入。
#[derive(Debug, Clone)]
pub struct NewWorkflowRun {
    pub id: Uuid,
    pub workflow_id: Option<Uuid>,
    pub name: String,
    pub owner_id: String,
    pub org_id: Option<Uuid>,
    pub thread_id: Uuid,
    pub parent_run_id: Option<Uuid>,
    pub params: Value,
}

/// 一个步骤的执行账本。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowRunStep {
    pub run_id: Uuid,
    pub step_id: String,
    pub attempt: i32,
    pub status: String,
    pub output_ref: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
}

#[derive(Debug, Error)]
pub enum WorkflowStoreError {
    #[error("workflow 已存在: {0}")]
    Conflict(String),
    #[error("workflow 不存在: {0}")]
    NotFound(String),
    #[error("workflow 版本冲突")]
    VersionConflict,
    #[error("存储不可用: {0}")]
    Unavailable(String),
}

impl WorkflowStoreError {
    pub(crate) fn unavailable(err: &sqlx::Error) -> Self {
        Self::Unavailable(err.to_string())
    }
}

#[async_trait]
pub trait WorkflowStore: Send + Sync + std::fmt::Debug {
    /// 新建；同名已存在 → [`WorkflowStoreError::Conflict`]。
    async fn create(&self, record: WorkflowRecord) -> Result<WorkflowRecord, WorkflowStoreError>;

    /// 更新已有行；不存在 → `NotFound`，版本不匹配 → `VersionConflict`。
    async fn update(
        &self,
        record: WorkflowRecord,
        expected_version: Option<i64>,
    ) -> Result<WorkflowRecord, WorkflowStoreError>;

    async fn get(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<WorkflowRecord>, WorkflowStoreError>;

    async fn get_by_id(&self, id: Uuid) -> Result<Option<WorkflowRecord>, WorkflowStoreError>;

    async fn list(
        &self,
        owner_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkflowRecord>, WorkflowStoreError>;

    /// 只删 user tier。`false` = 没有这一行。
    async fn delete(&self, owner_id: &str, name: &str) -> Result<bool, WorkflowStoreError>;

    async fn create_run(&self, new: NewWorkflowRun) -> Result<WorkflowRun, WorkflowStoreError>;

    async fn get_run(&self, run_id: Uuid) -> Result<Option<WorkflowRun>, WorkflowStoreError>;

    async fn list_runs(
        &self,
        owner_id: &str,
        workflow_name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkflowRun>, WorkflowStoreError>;

    /// `queued -> running` CAS。`false` = 已被别人认领或已终态。
    async fn claim_run(&self, run_id: Uuid) -> Result<bool, WorkflowStoreError>;

    async fn set_current_step(
        &self,
        run_id: Uuid,
        step: Option<&str>,
    ) -> Result<(), WorkflowStoreError>;

    /// 写终态；只从 queued/running 推进。`false` = 已经是终态（幂等）。
    async fn finish_run(
        &self,
        run_id: Uuid,
        status: WorkflowRunStatus,
        result_ref: Option<&str>,
        error: Option<&str>,
        tokens: Option<&Value>,
    ) -> Result<bool, WorkflowStoreError>;

    /// 取消：`queued/running -> cancelled`，归属校验在 SQL / 内存查询里。
    async fn cancel_run(&self, run_id: Uuid, owner_id: &str) -> Result<bool, WorkflowStoreError>;

    async fn is_cancelled(&self, run_id: Uuid) -> Result<bool, WorkflowStoreError>;

    async fn upsert_step(&self, step: WorkflowRunStep) -> Result<(), WorkflowStoreError>;

    async fn list_steps(&self, run_id: Uuid) -> Result<Vec<WorkflowRunStep>, WorkflowStoreError>;
}

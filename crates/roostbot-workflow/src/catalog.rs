//! 给 HTTP 面与 agent 工具共用的存储/运行接口。
//!
//! 定义层（本 crate）不认识数据库；API 用 `WorkflowStore` 实现这个 trait，
//! 工具只拿 `Arc<dyn WorkflowCatalog>`，因此 `roostbot-tools` 不直接依赖
//! `roostbot-store` / `roostbot-db`。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::definition::WorkflowDefinition;
use crate::error::WorkflowError;

/// 列表项（`GET /api/v1/workflows` / `ListWorkflows` 共用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub name: String,
    pub description: Option<String>,
    /// `builtin` | `user`
    pub source: String,
    pub valid: bool,
    pub version: i64,
}

/// 创建输入。
#[derive(Debug, Clone)]
pub struct CreateWorkflowInput {
    pub name: String,
    pub description: Option<String>,
    pub definition: WorkflowDefinition,
}

/// 更新输入。
#[derive(Debug, Clone)]
pub struct UpdateWorkflowInput {
    pub name: String,
    pub description: Option<String>,
    pub definition: WorkflowDefinition,
    /// 乐观并发：与当前 version 不一致 → [`WorkflowError::VersionConflict`]。
    pub expected_version: Option<i64>,
}

/// 运行请求。
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub workflow: String,
    pub params: Value,
    /// 子 agent 的父线程（归属、工作区、身份都从这里继承）。
    pub thread_id: Uuid,
    /// 发起这次运行的回合（可选，仅记账）。
    pub parent_run_id: Option<Uuid>,
    pub description: Option<String>,
}

/// 运行已入队的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunCreated {
    pub run_id: Uuid,
    pub thread_id: Uuid,
    pub status: String,
}

/// 工具的宿主接口。实现放在 API 层（有 store / job queue）。
#[async_trait]
pub trait WorkflowCatalog: Send + Sync + std::fmt::Debug {
    /// 内置 + 当前用户的；同名 user 覆盖 builtin。
    async fn list(&self, owner_id: &str) -> Result<Vec<WorkflowSummary>, WorkflowError>;

    async fn get(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<WorkflowDefinition>, WorkflowError>;

    async fn create(
        &self,
        owner_id: &str,
        input: CreateWorkflowInput,
    ) -> Result<WorkflowSummary, WorkflowError>;

    async fn update(
        &self,
        owner_id: &str,
        input: UpdateWorkflowInput,
    ) -> Result<WorkflowSummary, WorkflowError>;

    /// 只删 user tier。`false` = 没有这条 user workflow。
    async fn delete(&self, owner_id: &str, name: &str) -> Result<bool, WorkflowError>;

    /// 创建 `workflow_run` 并入队 `workflow_run` job。
    async fn run(&self, owner_id: &str, request: RunRequest) -> Result<RunCreated, WorkflowError>;
}

//! Workflow 工具（issue #180）：`list_workflows` / `create_workflow` /
//! `update_workflow` / `delete_workflow` / `run_workflow`。
//!
//! 工具只依赖 [`roostbot_workflow::WorkflowCatalog`]；实现（存储 + job 队列）
//! 在 API 层注入，所以这个 crate 不需要认识数据库。`owner_id` 在构造时绑定
//! （`ToolCtx` 只有线程/回合，没有用户），与其它按用户装配的工具一致。
//!
//! 边界（设计 §9.6）：
//! - 创建/修改只写定义，不执行、不消耗模型；
//! - `run_workflow` 只创建 run + job，父回合不阻塞；
//! - 定义始终是 JSON DAG，没有 inline JS / 表达式。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_workflow::{
    CreateWorkflowInput, RunRequest, UpdateWorkflowInput, WorkflowCatalog, WorkflowDefinition,
    WorkflowError,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 工具名（HTTP / bot allow 名单共用）。
pub const LIST_WORKFLOWS_TOOL: &str = "list_workflows";
pub const CREATE_WORKFLOW_TOOL: &str = "create_workflow";
pub const UPDATE_WORKFLOW_TOOL: &str = "update_workflow";
pub const DELETE_WORKFLOW_TOOL: &str = "delete_workflow";
pub const RUN_WORKFLOW_TOOL: &str = "run_workflow";

fn to_tool_error(err: WorkflowError) -> ToolError {
    match err {
        WorkflowError::NotFound(message) => ToolError::NotFound(message),
        WorkflowError::AlreadyExists(_) | WorkflowError::VersionConflict => {
            ToolError::Conflict(err.to_string())
        }
        WorkflowError::Validation { .. } | WorkflowError::InvalidParams(_) => {
            ToolError::InvalidArgs(err.to_string())
        }
        other => ToolError::Failed(other.to_string()),
    }
}

fn parse_definition(value: Value) -> Result<WorkflowDefinition, ToolError> {
    WorkflowDefinition::from_value(value)
        .map_err(|err| ToolError::InvalidArgs(format!("definition 非法: {err}")))
}

fn output(value: &Value, preview: String) -> ToolOutput {
    ToolOutput {
        content: value.to_string(),
        preview,
        events: Vec::new(),
        artifact: None,
    }
}

// --------------------------------------------------------------- list

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct ListWorkflowsArgs {}

/// `list_workflows`
#[derive(Debug)]
pub struct ListWorkflows {
    catalog: Arc<dyn WorkflowCatalog>,
    owner: String,
}

impl ListWorkflows {
    #[must_use]
    pub fn new(catalog: Arc<dyn WorkflowCatalog>, owner: impl Into<String>) -> Self {
        Self {
            catalog,
            owner: owner.into(),
        }
    }
}

#[async_trait]
impl Tool for ListWorkflows {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ListWorkflowsArgs>(
            LIST_WORKFLOWS_TOOL,
            "列出内置与当前用户保存的 workflow（同名用户定义覆盖内置）。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, _args: Value) -> Result<ToolOutput, ToolError> {
        let workflows = self
            .catalog
            .list(&self.owner)
            .await
            .map_err(to_tool_error)?;
        let count = workflows.len();
        Ok(output(
            &json!({ "workflows": workflows }),
            format!("{count} 个 workflow"),
        ))
    }
}

// ------------------------------------------------------------- create

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct CreateWorkflowArgs {
    /// `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// WorkflowDefinition（JSON DAG；不是脚本）。
    pub definition: Value,
}

/// `create_workflow`
#[derive(Debug)]
pub struct CreateWorkflow {
    catalog: Arc<dyn WorkflowCatalog>,
    owner: String,
}

impl CreateWorkflow {
    #[must_use]
    pub fn new(catalog: Arc<dyn WorkflowCatalog>, owner: impl Into<String>) -> Self {
        Self {
            catalog,
            owner: owner.into(),
        }
    }
}

#[async_trait]
impl Tool for CreateWorkflow {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<CreateWorkflowArgs>(
            CREATE_WORKFLOW_TOOL,
            "把一套编排保存成可复用 workflow。只保存、不执行；执行用 run_workflow。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: CreateWorkflowArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let summary = self
            .catalog
            .create(
                &self.owner,
                CreateWorkflowInput {
                    name: parsed.name,
                    description: parsed.description,
                    definition: parse_definition(parsed.definition)?,
                },
            )
            .await
            .map_err(to_tool_error)?;
        Ok(output(
            &json!(summary),
            format!("已保存 {} v{}", summary.name, summary.version),
        ))
    }
}

// ------------------------------------------------------------- update

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct UpdateWorkflowArgs {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub definition: Value,
    /// 读到时的 version；不一致 → 冲突，避免覆盖别人的修改。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<i64>,
}

/// `update_workflow`
#[derive(Debug)]
pub struct UpdateWorkflow {
    catalog: Arc<dyn WorkflowCatalog>,
    owner: String,
}

impl UpdateWorkflow {
    #[must_use]
    pub fn new(catalog: Arc<dyn WorkflowCatalog>, owner: impl Into<String>) -> Self {
        Self {
            catalog,
            owner: owner.into(),
        }
    }
}

#[async_trait]
impl Tool for UpdateWorkflow {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<UpdateWorkflowArgs>(
            UPDATE_WORKFLOW_TOOL,
            "更新一个用户 workflow 的定义。传 expected_version 防并发覆盖。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: UpdateWorkflowArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let summary = self
            .catalog
            .update(
                &self.owner,
                UpdateWorkflowInput {
                    name: parsed.name,
                    description: parsed.description,
                    definition: parse_definition(parsed.definition)?,
                    expected_version: parsed.expected_version,
                },
            )
            .await
            .map_err(to_tool_error)?;
        Ok(output(
            &json!(summary),
            format!("已更新 {} v{}", summary.name, summary.version),
        ))
    }
}

// ------------------------------------------------------------- delete

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct DeleteWorkflowArgs {
    pub name: String,
}

/// `delete_workflow`
#[derive(Debug)]
pub struct DeleteWorkflow {
    catalog: Arc<dyn WorkflowCatalog>,
    owner: String,
}

impl DeleteWorkflow {
    #[must_use]
    pub fn new(catalog: Arc<dyn WorkflowCatalog>, owner: impl Into<String>) -> Self {
        Self {
            catalog,
            owner: owner.into(),
        }
    }
}

#[async_trait]
impl Tool for DeleteWorkflow {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<DeleteWorkflowArgs>(
            DELETE_WORKFLOW_TOOL,
            "删除一个用户 workflow（内置定义不受影响；删除后同名内置重新可见）。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: DeleteWorkflowArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let deleted = self
            .catalog
            .delete(&self.owner, &parsed.name)
            .await
            .map_err(to_tool_error)?;
        if !deleted {
            return Err(ToolError::NotFound(format!(
                "没有用户保存的 workflow: {}",
                parsed.name
            )));
        }
        Ok(output(
            &json!({"deleted": true, "name": parsed.name}),
            "已删除".to_owned(),
        ))
    }
}

// ---------------------------------------------------------------- run

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct RunWorkflowArgs {
    /// workflow 名（用户定义优先，其次内置）。
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `run_workflow`
#[derive(Debug)]
pub struct RunWorkflow {
    catalog: Arc<dyn WorkflowCatalog>,
    owner: String,
}

impl RunWorkflow {
    #[must_use]
    pub fn new(catalog: Arc<dyn WorkflowCatalog>, owner: impl Into<String>) -> Self {
        Self {
            catalog,
            owner: owner.into(),
        }
    }
}

#[async_trait]
impl Tool for RunWorkflow {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<RunWorkflowArgs>(
            RUN_WORKFLOW_TOOL,
            "运行一个 workflow：创建后台 run 并立即返回，不阻塞本回合。\
             进度由 workflow 帧推送；结果用 run_id 查询。",
        )
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: RunWorkflowArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let created = self
            .catalog
            .run(
                &self.owner,
                RunRequest {
                    workflow: parsed.workflow,
                    params: parsed
                        .params
                        .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
                    thread_id: ctx.thread_id.as_uuid(),
                    parent_run_id: Some(ctx.run_id.as_uuid()),
                    description: parsed.description,
                },
            )
            .await
            .map_err(to_tool_error)?;
        Ok(output(
            &json!(created),
            format!("已排队 {}", created.run_id),
        ))
    }
}

/// 把五个 workflow 工具注册进 registry。
#[must_use]
pub fn with_workflow_tools(
    registry: roostbot_agent::ToolRegistry,
    catalog: Arc<dyn WorkflowCatalog>,
    owner: &str,
) -> roostbot_agent::ToolRegistry {
    registry.register(Arc::new(ListWorkflows::new(Arc::clone(&catalog), owner)));
    registry.register(Arc::new(CreateWorkflow::new(Arc::clone(&catalog), owner)));
    registry.register(Arc::new(UpdateWorkflow::new(Arc::clone(&catalog), owner)));
    registry.register(Arc::new(DeleteWorkflow::new(Arc::clone(&catalog), owner)));
    registry.register(Arc::new(RunWorkflow::new(catalog, owner)));
    registry
}

//! Workflow 的存储/运行门面（issue #180）。
//!
//! - 实现 [`roostbot_workflow::WorkflowCatalog`]：给 agent 工具用；
//! - HTTP 路由直接调用这里的 helper（列表 / 保存 / 运行）；
//! - 内置定义从 `roostbot_workflow::builtin` 读取，用户同名覆盖；
//! - 创建 run 只落账本 + 排 `workflow_run` job，执行在 worker。

use std::collections::BTreeMap;

use async_trait::async_trait;
use roostbot_store::{
    NewWorkflowRun, WorkflowRecord, WorkflowRunStatus, WorkflowSource, WorkflowStoreError,
};
use roostbot_workflow::{
    CreateWorkflowInput, RunCreated, RunRequest, UpdateWorkflowInput, WorkflowCatalog,
    WorkflowDefinition, WorkflowError, WorkflowSummary, validate, validate_name, validate_params,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::state::AppState;

/// `jobs.kind`：worker 消费后执行 DAG。
pub const WORKFLOW_RUN_JOB: &str = "workflow_run";
/// 单用户列表上限。
const MAX_LIST: usize = 200;

/// 从存储/内置解析一个已校验的定义。
///
/// # Errors
/// 定义非法或不存在。
pub async fn resolve_definition(
    state: &AppState,
    owner_id: &str,
    name: &str,
) -> Result<(WorkflowDefinition, Option<WorkflowRecord>), WorkflowError> {
    if let Some(record) = state
        .stores
        .workflow
        .get(owner_id, name)
        .await
        .map_err(map_store)?
    {
        let definition = parse_record_definition(&record)?;
        return Ok((definition, Some(record)));
    }
    let definition = roostbot_workflow::find_builtin(name)?
        .ok_or_else(|| WorkflowError::NotFound(name.to_owned()))?;
    Ok((definition, None))
}

/// 把落库的 JSON 解析成定义并再校验一次（run 前校验）。
///
/// # Errors
/// JSON 形状或校验失败。
pub fn parse_record_definition(
    record: &WorkflowRecord,
) -> Result<WorkflowDefinition, WorkflowError> {
    let definition = WorkflowDefinition::from_value(record.definition.clone())?;
    validate(&definition)?;
    Ok(definition)
}

/// 列表：内置 + 用户（用户同名覆盖内置）。
///
/// # Errors
/// 存储或内置资源非法。
pub async fn list_summaries(
    state: &AppState,
    owner_id: &str,
) -> Result<Vec<WorkflowSummary>, WorkflowError> {
    let mut by_name: BTreeMap<String, WorkflowSummary> = BTreeMap::new();
    for entry in roostbot_workflow::BUILTIN_WORKFLOWS {
        let definition = roostbot_workflow::builtin_definition(entry)?;
        by_name.insert(
            entry.name.to_owned(),
            WorkflowSummary {
                name: entry.name.to_owned(),
                description: definition.description.clone(),
                source: "builtin".to_owned(),
                valid: true,
                version: i64::from(definition.version),
            },
        );
    }
    let records = state
        .stores
        .workflow
        .list(owner_id, MAX_LIST)
        .await
        .map_err(map_store)?;
    for record in records {
        let valid = parse_record_definition(&record).is_ok();
        by_name.insert(
            record.name.clone(),
            WorkflowSummary {
                name: record.name,
                description: record.description,
                source: "user".to_owned(),
                valid,
                version: record.version,
            },
        );
    }
    Ok(by_name.into_values().collect())
}

/// 读取内置或用户定义（含来源）。
///
/// # Errors
/// 存储/解析失败或不存在。
pub async fn get_definition(
    state: &AppState,
    owner_id: &str,
    name: &str,
) -> Result<(WorkflowDefinition, String, i64), WorkflowError> {
    validate_name(name)?;
    let (definition, record) = resolve_definition(state, owner_id, name).await?;
    match record {
        Some(record) => Ok((definition, "user".to_owned(), record.version)),
        None => {
            let version = i64::from(definition.version);
            Ok((definition, "builtin".to_owned(), version))
        }
    }
}

/// 保存（创建或替换）。
///
/// # Errors
/// 校验失败、版本冲突或存储失败。
pub async fn save_definition(
    state: &AppState,
    owner_id: &str,
    name: &str,
    description: Option<String>,
    definition: WorkflowDefinition,
    expected_version: Option<i64>,
) -> Result<WorkflowSummary, WorkflowError> {
    validate_name(name)?;
    validate(&definition)?;
    let description = description.or_else(|| definition.description.clone());
    let record = WorkflowRecord {
        id: Uuid::now_v7(),
        owner_id: owner_id.to_owned(),
        org_id: None,
        name: name.to_owned(),
        description,
        source: WorkflowSource::User,
        definition: serde_json::to_value(&definition)?,
        definition_hash: definition_hash(&definition)?,
        version: 0,
        enabled: true,
        created_at: String::new(),
        updated_at: String::new(),
    };
    let existing = state
        .stores
        .workflow
        .get(owner_id, name)
        .await
        .map_err(map_store)?;
    let saved = if existing.is_some() {
        state
            .stores
            .workflow
            .update(record, expected_version)
            .await
            .map_err(map_store)?
    } else {
        if expected_version.is_some() {
            return Err(WorkflowError::VersionConflict);
        }
        state
            .stores
            .workflow
            .create(record)
            .await
            .map_err(map_store)?
    };
    Ok(WorkflowSummary {
        name: saved.name,
        description: saved.description,
        source: "user".to_owned(),
        valid: true,
        version: saved.version,
    })
}

/// 删除 user tier。
///
/// # Errors
/// 存储失败。
pub async fn delete_definition(
    state: &AppState,
    owner_id: &str,
    name: &str,
) -> Result<bool, WorkflowError> {
    validate_name(name)?;
    state
        .stores
        .workflow
        .delete(owner_id, name)
        .await
        .map_err(map_store)
}

/// 创建 run 并入队。
///
/// # Errors
/// 定义不存在/非法、参数违约、线程非法或存储失败。
pub async fn create_run(
    state: &AppState,
    owner_id: &str,
    request: RunRequest,
) -> Result<RunCreated, WorkflowError> {
    let (definition, record) = resolve_definition(state, owner_id, &request.workflow).await?;
    if let Some(schema) = &definition.params_schema {
        validate_params(schema, &request.params)?;
    }
    let run_id = Uuid::now_v7();
    let run = state
        .stores
        .workflow
        .create_run(NewWorkflowRun {
            id: run_id,
            workflow_id: record.as_ref().map(|record| record.id),
            name: request.workflow,
            owner_id: owner_id.to_owned(),
            org_id: None,
            thread_id: request.thread_id,
            parent_run_id: request.parent_run_id,
            params: request.params,
        })
        .await
        .map_err(map_store)?;
    enqueue_run(state, run_id).await?;
    Ok(RunCreated {
        run_id,
        thread_id: request.thread_id,
        status: run.status.as_str().to_owned(),
    })
}

async fn enqueue_run(state: &AppState, run_id: Uuid) -> Result<(), WorkflowError> {
    let Some(pool) = state.db.as_ref() else {
        // 内存模式没有 job 队列：run 留在 queued，API 仍可读。
        tracing::debug!(%run_id, "没有数据库，workflow run 未入队");
        return Ok(());
    };
    roostbot_db::JobRepo::enqueue(
        pool,
        WORKFLOW_RUN_JOB,
        &json!({ "workflow_run_id": run_id }),
        None,
    )
    .await
    .map_err(|err| WorkflowError::Store(err.to_string()))?;
    Ok(())
}

/// 结果/步骤输出落盘根目录。
#[must_use]
pub fn run_dir(state: &AppState, run_id: Uuid) -> std::path::PathBuf {
    state
        .settings
        .data_dir
        .join("workspaces")
        .join("workflows")
        .join(run_id.to_string())
}

fn definition_hash(definition: &WorkflowDefinition) -> Result<String, WorkflowError> {
    let encoded = serde_json::to_vec(definition)?;
    let digest = Sha256::digest(&encoded);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(format!("sha256:{hex}"))
}

fn map_store(err: WorkflowStoreError) -> WorkflowError {
    match err {
        WorkflowStoreError::Conflict(name) => WorkflowError::AlreadyExists(name),
        WorkflowStoreError::NotFound(name) => WorkflowError::NotFound(name),
        WorkflowStoreError::VersionConflict => WorkflowError::VersionConflict,
        WorkflowStoreError::Unavailable(message) => WorkflowError::Store(message),
    }
}

// ------------------------------------------------------------------ catalog

/// `roostbot-tools` 使用的 catalog 实现。
#[derive(Clone)]
pub struct StoreWorkflowCatalog {
    state: AppState,
}

impl StoreWorkflowCatalog {
    #[must_use]
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

impl std::fmt::Debug for StoreWorkflowCatalog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoreWorkflowCatalog")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl WorkflowCatalog for StoreWorkflowCatalog {
    async fn list(&self, owner_id: &str) -> Result<Vec<WorkflowSummary>, WorkflowError> {
        list_summaries(&self.state, owner_id).await
    }

    async fn get(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<WorkflowDefinition>, WorkflowError> {
        match resolve_definition(&self.state, owner_id, name).await {
            Ok((definition, _)) => Ok(Some(definition)),
            Err(WorkflowError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn create(
        &self,
        owner_id: &str,
        input: CreateWorkflowInput,
    ) -> Result<WorkflowSummary, WorkflowError> {
        validate_name(&input.name)?;
        validate(&input.definition)?;
        let record = WorkflowRecord {
            id: Uuid::now_v7(),
            owner_id: owner_id.to_owned(),
            org_id: None,
            name: input.name.clone(),
            description: input
                .description
                .or_else(|| input.definition.description.clone()),
            source: WorkflowSource::User,
            definition: serde_json::to_value(&input.definition)?,
            definition_hash: definition_hash(&input.definition)?,
            version: 0,
            enabled: true,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let saved = self
            .state
            .stores
            .workflow
            .create(record)
            .await
            .map_err(map_store)?;
        Ok(WorkflowSummary {
            name: saved.name,
            description: saved.description,
            source: "user".to_owned(),
            valid: true,
            version: saved.version,
        })
    }

    async fn update(
        &self,
        owner_id: &str,
        input: UpdateWorkflowInput,
    ) -> Result<WorkflowSummary, WorkflowError> {
        save_definition(
            &self.state,
            owner_id,
            &input.name,
            input.description,
            input.definition,
            input.expected_version,
        )
        .await
    }

    async fn delete(&self, owner_id: &str, name: &str) -> Result<bool, WorkflowError> {
        delete_definition(&self.state, owner_id, name).await
    }

    async fn run(&self, owner_id: &str, request: RunRequest) -> Result<RunCreated, WorkflowError> {
        create_run(&self.state, owner_id, request).await
    }
}

/// 供 HTTP 路由复用的 run 状态。
#[must_use]
pub fn run_status_is_terminal(status: WorkflowRunStatus) -> bool {
    status.is_terminal()
}

/// `params` 缺省值。
#[must_use]
pub fn params_or_empty(params: Option<Value>) -> Value {
    params.unwrap_or_else(|| Value::Object(serde_json::Map::new()))
}

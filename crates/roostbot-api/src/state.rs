//! 应用状态。所有 handler 只拿这一个东西。

use std::path::PathBuf;
use std::sync::Arc;

use roostbot_agent::model::Model;
use roostbot_core::{Settings, WorkspaceId};
use roostbot_store::{
    MemoryThreadStore, MemoryWorkspaceStore, PgThreadStore, PgWorkspaceStore, ThreadStore,
    WorkspaceStore,
};
use sqlx::PgPool;

use crate::admission::Admission;
use crate::demo_model::EchoModel;
use crate::runs::RunHub;

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    /// 本地不连库时可以为 `None`（`/health` 与 SSE 演示仍可用）。
    pub db: Option<PgPool>,
    /// 背压：在飞回合与 SSE 连接共用的预算。
    pub admission: Admission,
    /// 在飞回合的事件扇出（传输层，不是持久化）。
    pub runs: RunHub,
    /// 历史事实的存储。`DATABASE_URL` 有值 → Postgres，否则 → 内存。
    pub store: Arc<dyn ThreadStore>,
    /// 工作区元数据。选择逻辑与 [`ThreadStore`] 相同。
    pub workspaces: Arc<dyn WorkspaceStore>,
    /// 模型。默认回声模型（无状态，可连续多轮）；测试可注入录制模型。
    pub model: Arc<dyn Model>,
}

impl AppState {
    #[must_use]
    pub fn new(settings: Settings, db: Option<PgPool>) -> Self {
        Self::with_admission(settings, db, Admission::from_env())
    }

    /// 显式注入准入预算（测试把上限压到 1 时用）。
    #[must_use]
    pub fn with_admission(settings: Settings, db: Option<PgPool>, admission: Admission) -> Self {
        let store = default_store(&settings, db.as_ref());
        Self::with_components(settings, db, admission, store, Arc::new(EchoModel))
    }

    /// 显式注入全部组件（测试用：内存存储 + 录制模型）。
    #[must_use]
    pub fn with_components(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        model: Arc<dyn Model>,
    ) -> Self {
        let workspaces = default_workspace_store(&settings, db.as_ref());
        Self {
            settings: Arc::new(settings),
            db,
            admission,
            runs: RunHub::new(),
            store,
            workspaces,
            model,
        }
    }

    /// 显式注入工作区存储（测试要预置数据或换实现时用）。
    #[must_use]
    pub fn with_workspace_store(mut self, workspaces: Arc<dyn WorkspaceStore>) -> Self {
        self.workspaces = workspaces;
        self
    }

    /// 工作区根目录：`<data_dir>/workspaces/<workspace_id>`。
    ///
    /// **服务端决定**，不接受客户端传——让客户端决定根目录等于让它决定
    /// 要读写宿主机的哪个目录。
    #[must_use]
    pub fn workspace_root(&self, workspace_id: WorkspaceId) -> PathBuf {
        self.settings
            .data_dir
            .join("workspaces")
            .join(workspace_id.to_string())
    }

    pub fn db(&self) -> Result<&PgPool, crate::ApiError> {
        self.db
            .as_ref()
            .ok_or_else(|| crate::ApiError::ServiceUnavailable("数据库未配置".to_owned()))
    }
}

/// 存储选择：**只有两者都就绪才走 Postgres**。
///
/// 现有契约测试用 `database_url: None, db: None` 构造状态，必须落到内存实现，
/// 因此 `cargo test` 不依赖数据库。
fn default_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn ThreadStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgThreadStore::new(pool.clone())),
        _ => Arc::new(MemoryThreadStore::new()),
    }
}

/// 工作区存储的选择逻辑与线程存储保持一致。
fn default_workspace_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn WorkspaceStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgWorkspaceStore::new(pool.clone())),
        _ => Arc::new(MemoryWorkspaceStore::new()),
    }
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("env", &self.settings.env.as_str())
            .field("db", &self.db.is_some())
            .field("max_inflight", &self.admission.limit())
            .field("active_runs", &self.runs.len())
            .finish_non_exhaustive()
    }
}

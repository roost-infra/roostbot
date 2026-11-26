//! 应用状态。所有 handler 只拿这一个东西。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use roostbot_agent::model::Model;
use roostbot_core::{Settings, WorkspaceId};
use roostbot_store::{
    ApprovalStore, ArtifactStore, McpStore, MemoryApprovalStore, MemoryArtifactStore,
    MemoryMcpStore, MemoryThreadStore, MemoryUserStore, MemoryWorkspaceStore, PgApprovalStore,
    PgArtifactStore, PgMcpStore, PgThreadStore, PgUserStore, PgWorkspaceStore, ThreadStore,
    UserStore, WorkspaceStore,
};
use sqlx::PgPool;

use crate::admission::Admission;
use crate::artifacts::{ArtifactBlobs, ArtifactSource, DirArtifactBlobs, DirWorkspaceSource};
use crate::catalog::{
    DEFAULT_MODELS_FILE, FixedModelFactory, MODELS_PATH_ENV, ModelCatalog, ModelFactory,
    ProviderModelFactory,
};
use crate::runs::RunHub;
use crate::secrets::{SecretBox, V1SecretBox};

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
    /// 用户中心（资料 / 偏好 / BYOK key / 交易权限）。选择逻辑同 [`ThreadStore`]。
    pub users: Arc<dyn UserStore>,
    /// 密钥封装器（用户 BYOK key 与 MCP vault 共用）。
    /// v1 是 base64 占位（**不是加密**），接 KMS 时只换这一处实现。
    pub secrets: Arc<dyn SecretBox>,
    /// MCP 配置与 vault 密钥的存储。选择规则与 [`Self::store`] 一致。
    pub mcp: Arc<dyn McpStore>,
    /// 启动时加载的模型目录（只读）。`GET /v1/models` 与回合校验都读它。
    pub catalog: Arc<ModelCatalog>,
    /// 模型工厂。生产实现走 provider 适配器；测试注入假工厂，避免打网络。
    pub model_factory: Arc<dyn ModelFactory>,
    /// 工作区元数据。选择逻辑与 [`ThreadStore`] 相同。
    pub workspaces: Arc<dyn WorkspaceStore>,
    /// 制品元数据（分享码、版本、评论）。选择规则与 [`Self::store`] 相同。
    pub artifacts: Arc<dyn ArtifactStore>,
    /// 审批与线程级放行规则（批次 3）。选择规则与 [`Self::store`] 相同。
    pub approvals: Arc<dyn ApprovalStore>,
    /// 读工作区文件。批次 1 合并后可换成读 `workspaces.root_path`（见 `artifacts/source.rs`）。
    pub artifact_source: Arc<dyn ArtifactSource>,
    /// 快照落盘目录。
    pub artifact_blobs: Arc<dyn ArtifactBlobs>,
    /// 线程首次选定的模型。
    ///
    /// v1 的限制：`ThreadStore` 还没有写 `settings` 的接口，所以这里在进程内记录一份
    /// （内存存储同时也会把 `settings.model` 写进线程；Postgres 目前只读不写）。
    /// 构造失败的模型：下一次 `GET /v1/models` 标 `available: false`。
    failed_models: Arc<Mutex<HashSet<String>>>,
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
        let artifacts = default_artifact_store(&settings, db.as_ref());
        let catalog = Arc::new(load_catalog());
        let factory: Arc<dyn ModelFactory> = Arc::new(ProviderModelFactory);
        Self::with_artifacts(settings, db, admission, store, artifacts, catalog, factory)
    }

    /// 兼容旧调用方（测试）：固定返回同一个模型，目录用默认加载结果。
    #[must_use]
    pub fn with_components(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        model: Arc<dyn Model>,
    ) -> Self {
        let catalog = Arc::new(load_catalog());
        let factory: Arc<dyn ModelFactory> = Arc::new(FixedModelFactory::new(model));
        let artifacts = default_artifact_store(&settings, db.as_ref());
        Self::with_artifacts(settings, db, admission, store, artifacts, catalog, factory)
    }

    /// 兼容旧调用方：制品存储按默认规则构造。
    #[must_use]
    pub fn with_model_factory(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        catalog: Arc<ModelCatalog>,
        model_factory: Arc<dyn ModelFactory>,
    ) -> Self {
        let artifacts = default_artifact_store(&settings, db.as_ref());
        Self::with_artifacts(
            settings,
            db,
            admission,
            store,
            artifacts,
            catalog,
            model_factory,
        )
    }

    /// 显式注入全部组件（测试用：内存存储 + 自定义目录 + 假工厂）。
    #[must_use]
    pub fn with_artifacts(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        artifacts: Arc<dyn ArtifactStore>,
        catalog: Arc<ModelCatalog>,
        model_factory: Arc<dyn ModelFactory>,
    ) -> Self {
        // 先按 `&settings` 选好存储，再把 settings move 进 Arc。
        let workspaces = default_workspace_store(&settings, db.as_ref());
        let users = default_user_store(&settings, db.as_ref());
        let mcp = default_mcp_store(&settings, db.as_ref());
        let approvals = default_approval_store(&settings, db.as_ref());

        Self {
            settings: Arc::new(settings),
            db,
            admission,
            runs: RunHub::new(),
            store,
            users,
            secrets: Arc::new(V1SecretBox),
            mcp,
            catalog,
            model_factory,
            workspaces,
            artifacts,
            approvals,
            artifact_source: Arc::new(DirWorkspaceSource::from_env()),
            artifact_blobs: Arc::new(DirArtifactBlobs::from_env()),
            failed_models: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// 显式注入用户存储（测试预置 tier / 数据时用）。
    #[must_use]
    pub fn with_user_store(mut self, users: Arc<dyn UserStore>) -> Self {
        self.users = users;
        self
    }

    /// 显式注入密钥封装器（测试或换 KMS 实现时用）。
    #[must_use]
    pub fn with_secret_box(mut self, secrets: Arc<dyn SecretBox>) -> Self {
        self.secrets = secrets;
        self
    }

    /// 记下"这个模型构造失败"；列表接口据此标 `available: false`。
    pub fn mark_model_unavailable(&self, key: &str) {
        self.failed_models
            .lock()
            .expect("失败模型表锁未被毒化")
            .insert(key.to_owned());
    }

    #[must_use]
    pub fn is_model_unavailable(&self, key: &str) -> bool {
        self.failed_models
            .lock()
            .expect("失败模型表锁未被毒化")
            .contains(key)
    }

    /// 显式注入制品来源（测试用假实现）。
    #[must_use]
    pub fn with_artifact_source<S>(mut self, source: Arc<S>) -> Self
    where
        S: ArtifactSource + 'static,
    {
        self.artifact_source = source;
        self
    }

    /// 显式注入了快照落盘实现（测试用假实现）。
    #[must_use]
    pub fn with_artifact_blobs<B>(mut self, blobs: Arc<B>) -> Self
    where
        B: ArtifactBlobs + 'static,
    {
        self.artifact_blobs = blobs;
        self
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

/// 清单路径：`ROOSTBOT_MODELS_PATH` 优先，否则进程工作目录下的 `models.json`。
fn catalog_path() -> PathBuf {
    std::env::var(MODELS_PATH_ENV)
        .map_or_else(|_| PathBuf::from(DEFAULT_MODELS_FILE), PathBuf::from)
}

/// 加载清单。**不因为文件缺失而启动失败**：开发模式回退到进程内 echo，
/// 保证 `cargo run` 零配置能发消息；生产环境应始终部署 `models.json`。
fn load_catalog() -> ModelCatalog {
    let path = catalog_path();
    match ModelCatalog::load(&path) {
        Ok(catalog) if !catalog.is_empty() => catalog,
        Ok(_) => {
            tracing::warn!(
                path = %path.display(),
                "模型清单不存在或为空；回退到进程内 echo 模型（零配置开发）"
            );
            ModelCatalog::dev_echo()
        }
        Err(err) => {
            tracing::error!(
                path = %path.display(),
                error = %err,
                "模型清单加载失败；回退到进程内 echo 模型"
            );
            ModelCatalog::dev_echo()
        }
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

/// 工作区存储选择：与 [`default_store`] 同一套规则。
fn default_workspace_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn WorkspaceStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgWorkspaceStore::new(pool.clone())),
        _ => Arc::new(MemoryWorkspaceStore::new()),
    }
}

/// 用户存储的选择逻辑与线程存储保持一致：**数据库就绪才走 Postgres**。
fn default_user_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn UserStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgUserStore::new(pool.clone())),
        _ => Arc::new(MemoryUserStore::new()),
    }
}

/// 制品存储选择：与 [`default_store`] 同一套规则。
fn default_artifact_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn ArtifactStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgArtifactStore::new(pool.clone())),
        _ => Arc::new(MemoryArtifactStore::new()),
    }
}

/// MCP 存储选择：与 [`default_store`] 同一规则，保证测试永远落到内存实现。
fn default_mcp_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn McpStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgMcpStore::new(pool.clone())),
        _ => Arc::new(MemoryMcpStore::new()),
    }
}

/// 审批存储选择：与 [`default_store`] 同一规则。
///
/// 多副本时 API 的 broker 会轮询**同一个数据库**；答案落库后任意实例都能看到。
fn default_approval_store(settings: &Settings, db: Option<&PgPool>) -> Arc<dyn ApprovalStore> {
    match (settings.database_url.is_some(), db) {
        (true, Some(pool)) => Arc::new(PgApprovalStore::new(pool.clone())),
        _ => Arc::new(MemoryApprovalStore::new()),
    }
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("env", &self.settings.env.as_str())
            .field("db", &self.db.is_some())
            .field("max_inflight", &self.admission.limit())
            .field("active_runs", &self.runs.len())
            .field("models", &self.catalog.is_empty())
            .finish_non_exhaustive()
    }
}

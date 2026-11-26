//! 应用状态。所有 handler 只拿这一个东西。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use roostbot_agent::model::Model;
use roostbot_core::{Settings, WorkspaceId};
use roostbot_exec::SandboxProvider;
use roostbot_sandbox::{DEFAULT_IMAGE, ProviderRegistry, SandboxSettings};
use roostbot_store::{
    ApprovalStore, ArtifactStore, AutomationStore, BotStore, ComputerStore, DiskMemoryStore,
    MarketStore, McpStore, MemoryApprovalStore, MemoryArtifactStore, MemoryAutomationStore,
    MemoryBotStore, MemoryComputerStore, MemoryMarketStore, MemoryMcpStore, MemoryShareLinkStore,
    MemorySkillStore, MemoryStore, MemoryThreadStore, MemoryUserStore, MemoryWorkspaceStore,
    PgApprovalStore, PgArtifactStore, PgAutomationStore, PgBotStore, PgComputerStore,
    PgMarketStore, PgMcpStore, PgShareLinkStore, PgSkillStore, PgThreadStore, PgUserStore,
    PgWorkspaceStore, ShareLinkStore, SkillStore, ThreadStore, UserStore, WorkspaceStore,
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

/// 默认沙箱 provider：按环境配置构造注册表；配置坏掉时退回 docker。
///
/// 生产入口（`apps/server`）会显式构造注册表并注入，**启动即失败**；
/// 这里的回退只服务"没有注入 provider"的测试与无数据库开发。
fn default_sandbox() -> Arc<dyn SandboxProvider> {
    match ProviderRegistry::from_settings(&SandboxSettings::from_env()) {
        Ok(registry) => Arc::new(registry),
        Err(error) => {
            tracing::warn!(%error, "沙箱配置不可用，回退到 docker 默认 provider");
            Arc::new(roostbot_sandbox::docker::DockerProvider::new(DEFAULT_IMAGE))
        }
    }
}

/// 所有持久化存储的集合。
///
/// **新模块只加这里的字段**（外加 [`Stores::from_settings`] 里的一行），不再动
/// [`AppState`] 本体——这样多个批次同时合入时不会在 `state.rs` 的结构体上互相冲突。
#[derive(Clone)]
pub struct Stores {
    /// 历史事实（线程 / 回合 / items）。
    pub thread: Arc<dyn ThreadStore>,
    /// 工作区元数据。
    pub workspace: Arc<dyn WorkspaceStore>,
    /// 制品元数据（分享码、版本、评论）。
    pub artifact: Arc<dyn ArtifactStore>,
    /// MCP 配置与 vault 密钥。
    pub mcp: Arc<dyn McpStore>,
    /// 用户中心（资料 / 偏好 / BYOK key / 交易权限）。
    pub user: Arc<dyn UserStore>,
    /// 审批与线程级放行规则。
    pub approval: Arc<dyn ApprovalStore>,
    /// 自动化（定时任务）。
    pub automations: Arc<dyn AutomationStore>,
    /// 多智能体：bot 身份、房间、私信。
    pub bots: Arc<dyn BotStore>,
    /// 行情 / 新闻代理层：上游响应缓存 + 上游健康度（不含行情事实）。
    pub market: Arc<dyn MarketStore>,
    /// 记忆（挂载点后端；DiskMemoryStore，两种模式同一个实现）。
    pub memory: Arc<dyn MemoryStore>,
    /// 技能（用户级与工作区级）。
    pub skills: Arc<dyn SkillStore>,
    /// 分享链接（匿名只读入口的分享码）。批次 9a 新增。
    pub share_links: Arc<dyn ShareLinkStore>,
    /// 电脑（机器）与其 SSH 配对。批次 11 新增。
    pub computers: Arc<dyn ComputerStore>,
}

impl Stores {
    /// 默认存储：**唯一的"Pg 还是内存"判定点**。
    ///
    /// 现有契约测试用 `database_url: None, db: None` 构造状态，必须落到内存实现，
    /// 因此 `cargo test` 不依赖数据库。
    #[must_use]
    pub fn from_settings(settings: &Settings, db: Option<&PgPool>) -> Self {
        // 记忆的真相是磁盘（`docs/design/memory.md` §4），两种模式同一个实现。
        let memory: Arc<dyn MemoryStore> = Arc::new(DiskMemoryStore::new(&settings.data_dir));
        match (settings.database_url.is_some(), db) {
            (true, Some(pool)) => Self {
                thread: Arc::new(PgThreadStore::new(pool.clone())),
                workspace: Arc::new(PgWorkspaceStore::new(pool.clone())),
                artifact: Arc::new(PgArtifactStore::new(pool.clone())),
                mcp: Arc::new(PgMcpStore::new(pool.clone())),
                user: Arc::new(PgUserStore::new(pool.clone())),
                approval: Arc::new(PgApprovalStore::new(pool.clone())),
                automations: Arc::new(PgAutomationStore::new(pool.clone())),
                bots: Arc::new(PgBotStore::new(pool.clone())),
                market: Arc::new(PgMarketStore::new(pool.clone())),
                share_links: Arc::new(PgShareLinkStore::new(pool.clone())),
                memory: memory.clone(),
                skills: Arc::new(PgSkillStore::new(pool.clone())),
                computers: Arc::new(PgComputerStore::new(pool.clone())),
            },
            _ => Self {
                thread: Arc::new(MemoryThreadStore::new()),
                workspace: Arc::new(MemoryWorkspaceStore::new()),
                artifact: Arc::new(MemoryArtifactStore::new()),
                mcp: Arc::new(MemoryMcpStore::new()),
                user: Arc::new(MemoryUserStore::new()),
                approval: Arc::new(MemoryApprovalStore::new()),
                automations: Arc::new(MemoryAutomationStore::new()),
                bots: Arc::new(MemoryBotStore::new()),
                market: Arc::new(MemoryMarketStore::new()),
                share_links: Arc::new(MemoryShareLinkStore::new()),
                memory,
                skills: Arc::new(MemorySkillStore::new()),
                computers: Arc::new(MemoryComputerStore::new()),
            },
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    /// 本地不连库时可以为 `None`（`/health` 与 SSE 演示仍可用）。
    pub db: Option<PgPool>,
    /// 背压：在飞回合与 SSE 连接共用的预算。
    pub admission: Admission,
    /// 在飞回合的事件扇出（传输层，不是持久化）。
    pub runs: RunHub,
    /// 全部持久化存储。新模块只往 [`Stores`] 加字段。
    pub stores: Stores,
    /// 沙箱 provider（机器生命周期的唯一入口）。
    ///
    /// 生产注入 [`ProviderRegistry`]（默认 provider 门面 + "本部署有哪些 kind"）；
    /// 测试注入假 provider，所以 `cargo test` 不碰 docker/daytona。
    pub sandbox: Arc<dyn SandboxProvider>,
    /// 密钥封装器（用户 BYOK key 与 MCP vault 共用）。
    /// v1 是 base64 占位（**不是加密**），接 KMS 时只换这一处实现。
    pub secrets: Arc<dyn SecretBox>,
    /// 启动时加载的模型目录（只读）。`GET /v1/models` 与回合校验都读它。
    pub catalog: Arc<ModelCatalog>,
    /// 模型工厂。生产实现走 provider 适配器；测试注入假工厂，避免打网络。
    pub model_factory: Arc<dyn ModelFactory>,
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

/// [`AppState`] 的构造器：字段都自带默认值，调用方只覆盖关心的那几个。
pub struct AppStateBuilder {
    settings: Settings,
    db: Option<PgPool>,
    admission: Admission,
    thread: Option<Arc<dyn ThreadStore>>,
    workspace: Option<Arc<dyn WorkspaceStore>>,
    artifact: Option<Arc<dyn ArtifactStore>>,
    mcp: Option<Arc<dyn McpStore>>,
    user: Option<Arc<dyn UserStore>>,
    approval: Option<Arc<dyn ApprovalStore>>,
    market: Option<Arc<dyn MarketStore>>,
    memory: Option<Arc<dyn MemoryStore>>,
    skills: Option<Arc<dyn SkillStore>>,
    catalog: Option<Arc<ModelCatalog>>,
    model_factory: Option<Arc<dyn ModelFactory>>,
    artifact_source: Option<Arc<dyn ArtifactSource>>,
    artifact_blobs: Option<Arc<dyn ArtifactBlobs>>,
    secrets: Option<Arc<dyn SecretBox>>,
    computer: Option<Arc<dyn ComputerStore>>,
    sandbox: Option<Arc<dyn SandboxProvider>>,
}

impl AppStateBuilder {
    /// 显式注入准入预算（测试把上限压到 1 时用）。
    #[must_use]
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = admission;
        self
    }

    #[must_use]
    pub fn with_thread_store(mut self, store: Arc<dyn ThreadStore>) -> Self {
        self.thread = Some(store);
        self
    }

    #[must_use]
    pub fn with_workspace_store(mut self, store: Arc<dyn WorkspaceStore>) -> Self {
        self.workspace = Some(store);
        self
    }

    #[must_use]
    pub fn with_artifact_store(mut self, store: Arc<dyn ArtifactStore>) -> Self {
        self.artifact = Some(store);
        self
    }

    #[must_use]
    pub fn with_mcp_store(mut self, store: Arc<dyn McpStore>) -> Self {
        self.mcp = Some(store);
        self
    }

    #[must_use]
    pub fn with_user_store(mut self, store: Arc<dyn UserStore>) -> Self {
        self.user = Some(store);
        self
    }

    #[must_use]
    pub fn with_approval_store(mut self, store: Arc<dyn ApprovalStore>) -> Self {
        self.approval = Some(store);
        self
    }

    #[must_use]
    pub fn with_market_store(mut self, store: Arc<dyn MarketStore>) -> Self {
        self.market = Some(store);
        self
    }

    /// 显式注入记忆后端（测试用小容量夹具）。
    #[must_use]
    pub fn with_memory_store(mut self, store: Arc<dyn MemoryStore>) -> Self {
        self.memory = Some(store);
        self
    }

    /// 显式注入技能存储（测试用内存实现）。
    #[must_use]
    pub fn with_skill_store(mut self, store: Arc<dyn SkillStore>) -> Self {
        self.skills = Some(store);
        self
    }

    #[must_use]
    pub fn with_model_factory(mut self, model_factory: Arc<dyn ModelFactory>) -> Self {
        self.model_factory = Some(model_factory);
        self
    }

    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<ModelCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// 显式注入制品来源（测试用假实现）。
    #[must_use]
    pub fn with_artifact_source<S>(mut self, source: Arc<S>) -> Self
    where
        S: ArtifactSource + 'static,
    {
        self.artifact_source = Some(source);
        self
    }

    /// 显式注入快照落盘实现（测试用假实现）。
    #[must_use]
    pub fn with_artifact_blobs<B>(mut self, blobs: Arc<B>) -> Self
    where
        B: ArtifactBlobs + 'static,
    {
        self.artifact_blobs = Some(blobs);
        self
    }

    /// 显式注入密钥封装器（测试或换 KMS 实现时用）。
    #[must_use]
    pub fn with_secret_box(mut self, secrets: Arc<dyn SecretBox>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    /// 显式注入电脑存储（测试用内存实现）。
    #[must_use]
    pub fn with_computer_store(mut self, store: Arc<dyn ComputerStore>) -> Self {
        self.computer = Some(store);
        self
    }

    /// 显式注入沙箱 provider（测试用假实现；生产注入注册表）。
    #[must_use]
    pub fn with_sandbox_provider(mut self, sandbox: Arc<dyn SandboxProvider>) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    #[must_use]
    pub fn build(self) -> AppState {
        let mut stores = Stores::from_settings(&self.settings, self.db.as_ref());
        if let Some(store) = self.thread {
            stores.thread = store;
        }
        if let Some(store) = self.workspace {
            stores.workspace = store;
        }
        if let Some(store) = self.artifact {
            stores.artifact = store;
        }
        if let Some(store) = self.mcp {
            stores.mcp = store;
        }
        if let Some(store) = self.user {
            stores.user = store;
        }
        if let Some(store) = self.approval {
            stores.approval = store;
        }
        if let Some(store) = self.market {
            stores.market = store;
        }
        if let Some(store) = self.memory {
            stores.memory = store;
        }
        if let Some(store) = self.skills {
            stores.skills = store;
        }
        if let Some(store) = self.computer {
            stores.computers = store;
        }

        AppState {
            settings: Arc::new(self.settings),
            db: self.db,
            admission: self.admission,
            runs: RunHub::new(),
            stores,
            sandbox: self.sandbox.unwrap_or_else(default_sandbox),
            secrets: self.secrets.unwrap_or_else(|| Arc::new(V1SecretBox)),
            catalog: self.catalog.unwrap_or_else(|| Arc::new(load_catalog())),
            model_factory: self
                .model_factory
                .unwrap_or_else(|| Arc::new(ProviderModelFactory)),
            artifact_source: self
                .artifact_source
                .unwrap_or_else(|| Arc::new(DirWorkspaceSource::from_env())),
            artifact_blobs: self
                .artifact_blobs
                .unwrap_or_else(|| Arc::new(DirArtifactBlobs::from_env())),
            failed_models: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

impl AppState {
    /// 用默认存储、目录、工厂构造（生产入口）。
    #[must_use]
    pub fn new(settings: Settings, db: Option<PgPool>) -> Self {
        Self::with_admission(settings, db, Admission::from_env())
    }

    /// 显式注入准入预算（测试把上限压到 1 时用）。
    #[must_use]
    pub fn with_admission(settings: Settings, db: Option<PgPool>, admission: Admission) -> Self {
        Self::builder(settings, db)
            .with_admission(admission)
            .build()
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
        Self::builder(settings, db)
            .with_admission(admission)
            .with_thread_store(store)
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build()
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
        Self::builder(settings, db)
            .with_admission(admission)
            .with_thread_store(store)
            .with_catalog(catalog)
            .with_model_factory(model_factory)
            .build()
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
        Self::builder(settings, db)
            .with_admission(admission)
            .with_thread_store(store)
            .with_artifact_store(artifacts)
            .with_catalog(catalog)
            .with_model_factory(model_factory)
            .build()
    }

    /// 构造器入口：字段自带默认值，只覆盖关心的那几个。
    #[must_use]
    pub fn builder(settings: Settings, db: Option<PgPool>) -> AppStateBuilder {
        AppStateBuilder {
            settings,
            db,
            admission: Admission::from_env(),
            thread: None,
            workspace: None,
            artifact: None,
            mcp: None,
            user: None,
            approval: None,
            market: None,
            memory: None,
            skills: None,
            catalog: None,
            model_factory: None,
            artifact_source: None,
            artifact_blobs: None,
            secrets: None,
            computer: None,
            sandbox: None,
        }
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

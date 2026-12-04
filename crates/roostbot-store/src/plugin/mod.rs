//! 插件控制面：插件安装事实、页面插件开关、内容台状态（批次 12c）。
//!
//! 三张表同属"插件 / 内容台"这一块控制面，因此**一个 store trait、一个
//! `Stores` 字段**（`roostbot-api::Stores` 里只有 `plugins`）：
//! - `plugins`：用户上传的插件包（[`Plugin`]），只记录**安装事实**
//!   （plugin.json / mcp.json / README / 每组件结果）；
//! - `page_plugins`：页面级插件的开关 / 配置（[`PagePlugin`]），PATCH 即 upsert；
//! - `content_desk_state`：内容台状态，**每用户一行**（[`ContentDeskState`]）。
//!
//! 批次 12c 的边界：插件不是第四层配置，而是**分发包装**。安装 = 把包里的
//! `skills/<name>/` 与 `mcpServers` 条目 fan-out 到 `skills` / `mcp_servers`
//! 两张表（带 `source_plugin` provenance），agent 侧只看见技能与 MCP server。
//! 因此这里**没有工具清单**——`plugin.json` 不再声明 `tools`。
//!
//! 存储层只回答"有没有 / 是什么"，鉴权与状态码由 API 层决定（与其它模块一致）。

pub mod manifest;
pub mod memory;
pub mod pg;

pub use manifest::{
    MAX_MANIFEST_BYTES, MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES, MAX_README_BYTES, MAX_UNPACKED_BYTES,
    ManifestError, PLUGIN_NAME_PATTERN, PluginManifest, is_valid_plugin_name, is_valid_version,
};
pub use memory::MemoryPluginStore;
pub use pg::PgPluginStore;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

/// 单用户插件上限（**软上限**：count→insert 不在一个原子操作里，
/// 与 MCP 的 20 条上限相比这里只防"无限灌"，不承担并发正确性）。
pub const MAX_PLUGINS_PER_USER: usize = 64;

/// 组件种类。插件 fan-out 这三类；slash command 仍不在模型里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentKind {
    Skill,
    Mcp,
    Subagent,
}

impl ComponentKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Mcp => "mcp",
            Self::Subagent => "subagent",
        }
    }
}

/// 一条组件的安装结果。`status` 是安装行的词汇：
/// `created` / `exists` / `updated` / `invalid` / `skipped`。
///
/// 这份清单存在 `plugins.components` 里，**也**是安装响应里 report 的内容：
/// 没有落行的组件（名字非法、已存在）只能靠这里被看到。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginComponent {
    pub kind: ComponentKind,
    /// 包里的身份：`skills/` 下的目录名 / `mcpServers` 的 key。
    pub key: String,
    /// 落库后的行名（没有落行为空串）。
    #[serde(default)]
    pub name: String,
    pub status: String,
    /// 落库时名字被归一化过（subagent 的 `Reviewer.md` → `reviewer`）。
    #[serde(default)]
    pub renamed: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl PluginComponent {
    #[must_use]
    pub fn new(kind: ComponentKind, key: impl Into<String>, status: impl Into<String>) -> Self {
        let key = key.into();
        Self {
            kind,
            name: key.clone(),
            key,
            status: status.into(),
            renamed: false,
            reason: String::new(),
            warnings: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_renamed(mut self, renamed: bool) -> Self {
        self.renamed = renamed;
        self
    }

    #[must_use]
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = reason.into();
        self
    }

    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    #[must_use]
    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }
}

/// 插件包里的一个文件条目（ADR 0054 §3）。**只记清单，不记字节**。
///
/// 沙箱被重建后要按这份清单把控制面留存的包树重新 stage 进去，因此三样东西
/// 都要稳定：`path` 是相对**包根**的归一化路径（`/` 分隔、无 `.` / `..`），
/// `size` 是字节数，`sha256` 是内容的裸十六进制（不带 `sha256:` 前缀——那个前缀
/// 是整包指纹 `content_hash` 的写法，别混）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPackageFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// 一个已安装的插件。
#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    pub id: Uuid,
    pub user_id: String,
    /// 预留：v1 恒为 `None`（插件是用户级，路径里没有工作区段）。
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    /// 校验过的 plugin.json（原文保留，export 原样回写）。
    pub manifest: PluginManifest,
    /// mcp.json 原文（`None` = 包里没有这个文件）。export 原样回写。
    pub mcp_document: Option<Value>,
    /// README 原文（capped）。export 原样回写。
    pub readme: Option<String>,
    /// 安装报告里的每组件结果（含没有落行的 invalid / skipped）。
    pub components: Vec<PluginComponent>,
    /// 安装来源描述：multipart 上传为文件名，URL 安装为去掉 query/fragment 的
    /// 来源 URL（预签名凭据不落库）。
    pub source_ref: Option<String>,
    /// 整包规范化内容指纹（issue #255）。
    pub content_hash: String,
    /// 整棵包树的清单（ADR 0054 §3）。`[]` = 0096 之前装的 / 没留过树。
    pub package_manifest: Vec<PluginPackageFile>,
    /// 最近一次沙箱落地报告；`None` = 从没落地过（与"落地失败"区分）。
    pub provisioning: Option<Value>,
    pub enabled: bool,
    pub installed_at: String,
    pub updated_at: String,
}

/// 安装 / 更新插件的输入。`installed_at` 由存储分配。
#[derive(Debug, Clone)]
pub struct NewPlugin {
    pub user_id: String,
    pub workspace_id: Option<Uuid>,
    pub manifest: PluginManifest,
    pub mcp_document: Option<Value>,
    pub readme: Option<String>,
    pub components: Vec<PluginComponent>,
    pub source_ref: Option<String>,
    /// 整包规范化内容指纹（issue #255）。
    pub content_hash: String,
    /// 整棵包树的清单（ADR 0054 §3）。安装与更新都整份替换：它描述的是
    /// "当前这一版包含哪些文件"，不是跨版本累加的历史。
    pub package_manifest: Vec<PluginPackageFile>,
    /// 落地报告（ADR 0054 §4）。**只在 `create_plugin` 生效**：更新不写它
    /// （旧报告自带 `content_hash`，比清空更诚实），落地流程另用
    /// [`PluginStore::set_plugin_provisioning`] 补写。
    pub provisioning: Option<Value>,
    /// 新装时是否启用（API 默认 `true`；更新路径保留原值，不读这个字段）。
    pub enabled: bool,
}

impl Default for NewPlugin {
    /// 只为 `NewPlugin { …, ..Default::default() }` 这种结构体更新语法存在：
    /// 加字段时不必再去改每一个构造点。
    ///
    /// 缺省值刻意选成"合法但什么都不指向"：`enabled` 与 API 的缺省一致是 `true`
    /// （漏填时静默装成停用是最坏的一种"看起来成功了"），`manifest` 用一个能
    /// 通过校验的占位清单（[`PluginManifest`] 没有 `Default`，也不该有——空清单
    /// 不是合法插件）。`user_id` 留空会在插入时被外键拒绝，不会留下坏行。
    fn default() -> Self {
        Self {
            user_id: String::new(),
            workspace_id: None,
            manifest: PluginManifest::parse(&json!({ "name": "unnamed", "version": "0.0.0" }))
                .expect("占位清单必须能通过校验"),
            mcp_document: None,
            readme: None,
            components: Vec::new(),
            source_ref: None,
            content_hash: String::new(),
            package_manifest: Vec::new(),
            provisioning: None,
            enabled: true,
        }
    }
}

/// 插件 fan-out 出来的一个 subagent（`agents/<name>.md`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSubagent {
    pub id: Uuid,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub enabled: bool,
    pub source_plugin: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 写入用的 subagent 行（时间戳由存储分配）。
#[derive(Debug, Clone)]
pub struct NewPluginSubagent {
    pub user_id: String,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub source_plugin: String,
}

/// 页面级插件的开关与配置。`plugin_id` 是前端静态目录里的标识，不是 uuid。
#[derive(Debug, Clone, PartialEq)]
pub struct PagePlugin {
    pub plugin_id: String,
    pub enabled: bool,
    pub config: Value,
    pub created_at: String,
    pub updated_at: String,
}

/// `PATCH /page-plugins/{plugin_id}` 的字段语义：省略 = 不改。
#[derive(Debug, Clone, Default)]
pub struct PagePluginPatch {
    pub enabled: Option<bool>,
    pub config: Option<Value>,
}

/// 内容台状态（每用户一行）。
#[derive(Debug, Clone, PartialEq)]
pub struct ContentDeskState {
    pub payload: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Error)]
pub enum PluginStoreError {
    #[error("插件不存在: {0}")]
    NotFound(String),
    #[error("插件已存在: {0}")]
    Exists(String),
    #[error("插件数量达到上限 {limit}")]
    TooManyPlugins { limit: usize },
    #[error("插件存储不可用: {0}")]
    Unavailable(String),
}

/// 插件 / 页面插件 / 内容台的存储接口。
#[async_trait]
pub trait PluginStore: Send + Sync + std::fmt::Debug {
    // ---------------------------------------------------------------- 插件

    /// 某用户的全部插件，按安装时间倒序。
    async fn list_plugins(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<Plugin>, PluginStoreError>;

    /// 按名字取。**不在这里过滤 enabled**：调用方要能区分"没装"与"装了但停用"。
    async fn get_plugin(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<Plugin>, PluginStoreError>;

    /// 安装。同名已存在 → [`PluginStoreError::Exists`]；超过上限 → `TooManyPlugins`。
    async fn create_plugin(&self, plugin: NewPlugin) -> Result<Plugin, PluginStoreError>;

    /// 换安装事实（版本 / 描述 / plugin.json / mcp.json / README），
    /// 保留 `enabled`、`installed_at` 与 components（fan-out 之后再写）。
    async fn update_plugin(
        &self,
        user_id: &str,
        name: &str,
        plugin: NewPlugin,
    ) -> Result<Plugin, PluginStoreError>;

    /// 写组件安装报告（fan-out 完成后调用一次）。
    async fn set_components(
        &self,
        user_id: &str,
        name: &str,
        components: Vec<PluginComponent>,
    ) -> Result<Plugin, PluginStoreError>;

    async fn set_plugin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<Plugin, PluginStoreError>;

    /// 写沙箱落地报告（ADR 0054 §4；`POST /plugins/{name}/provision` 装完之后
    /// 调用一次）。
    ///
    /// 与 [`Self::set_components`] 的区别是**它不改安装事实**：报告是落地观测，
    /// 版本 / 指纹 / 组件一个字都不动，也不推进 `updated_at`——否则"上次更新"
    /// 会在用户只是重跑了一次落地时跳动。
    async fn set_plugin_provisioning(
        &self,
        user_id: &str,
        name: &str,
        report: Value,
    ) -> Result<Plugin, PluginStoreError>;

    /// 卸载；返回是否真的删掉了（`false` → 404）。
    async fn delete_plugin(&self, user_id: &str, name: &str) -> Result<bool, PluginStoreError>;

    // ---------------------------------------------------------------- 插件 subagent

    /// 建一行 subagent。同名（大小写不敏感）→
    /// [`PluginStoreError::Exists`]；由数据库唯一索引收敛并发。
    async fn create_plugin_subagent(
        &self,
        subagent: NewPluginSubagent,
    ) -> Result<PluginSubagent, PluginStoreError>;

    /// 某个插件 fan-out 出来的 subagent（含停用行）。
    async fn list_plugin_subagents(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<PluginSubagent>, PluginStoreError>;

    /// 卸载 / 更新：删掉某插件名下的 subagent，返回行名。
    async fn delete_plugin_subagents(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<String>, PluginStoreError>;

    /// 插件级启停：不删行，只翻 `enabled`。
    async fn set_plugin_subagents_enabled(
        &self,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, PluginStoreError>;

    // ---------------------------------------------------------------- 页面插件

    async fn list_page_plugins(&self, user_id: &str) -> Result<Vec<PagePlugin>, PluginStoreError>;

    /// 不存在则创建（`enabled` 默认 `false`，`config` 默认 `{}`）。
    async fn upsert_page_plugin(
        &self,
        user_id: &str,
        plugin_id: &str,
        patch: PagePluginPatch,
    ) -> Result<PagePlugin, PluginStoreError>;

    // ---------------------------------------------------------------- 内容台

    /// 读状态；没有行时**建一行默认值**（单行 upsert，重复调用幂等）。
    async fn content_desk_state(&self, user_id: &str)
    -> Result<ContentDeskState, PluginStoreError>;

    /// 覆盖写入状态，`updated_at` 由存储推进。
    async fn put_content_desk_state(
        &self,
        user_id: &str,
        payload: Value,
    ) -> Result<ContentDeskState, PluginStoreError>;
}

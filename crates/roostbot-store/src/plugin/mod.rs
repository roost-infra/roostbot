//! 插件控制面：插件清单、页面插件开关、内容台状态（批次 12b）。
//!
//! 三张表同属"插件 / 内容台"这一块控制面，因此**一个 store trait、一个
//! `Stores` 字段**（`roostbot-api::Stores` 里只有 `plugins`）：
//! - `plugins`：用户上传的插件（[`Plugin`]，正文是校验过的 [`PluginManifest`]）；
//! - `page_plugins`：页面级插件的开关 / 配置（[`PagePlugin`]），PATCH 即 upsert；
//! - `content_desk_state`：内容台状态，**每用户一行**（[`ContentDeskState`]）。
//!
//! 存储层只回答"有没有 / 是什么"，鉴权与状态码由 API 层决定（与其它模块一致）。
//!
//! 清单校验在 [`PluginManifest::parse`] 里完成，store **只接受已校验的清单**：
//! 写入路径因此不可能落下半成品（仿 `routes/mcp.rs` 的 import）。

pub mod manifest;
pub mod memory;
pub mod pg;

pub use manifest::{
    HIGH_RISK_PERMISSIONS, MAX_COMMANDS, MAX_MANIFEST_BYTES, MAX_PERMISSIONS, MAX_PLUGIN_TOOLS,
    MAX_UPLOAD_BYTES, ManifestError, PLUGIN_NAME_PATTERN, PluginManifest, PluginTool,
    is_high_risk_permission, is_valid_plugin_name,
};
pub use memory::MemoryPluginStore;
pub use pg::PgPluginStore;

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// 单用户插件上限（**软上限**：count→insert 不在一个原子操作里，
/// 与 MCP 的 20 条上限相比这里只防"无限灌"，不承担并发正确性）。
pub const MAX_PLUGINS_PER_USER: usize = 64;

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
    /// 校验过的清单本体（`name` / `version` / `description` 与上列字段同源）。
    pub manifest: PluginManifest,
    pub enabled: bool,
    pub installed_at: String,
    pub updated_at: String,
}

impl Plugin {
    /// 工具调用是否必须走审批：清单声明了高危权限就是。
    ///
    /// 这是"权限 → 审批"的唯一判定点，API 层与工具面都读它，避免两处规则漂移。
    #[must_use]
    pub fn requires_approval(&self) -> bool {
        self.manifest.has_high_risk_permissions()
    }
}

/// 安装 / 更新插件的输入。`installed_at` 由存储分配。
#[derive(Debug, Clone)]
pub struct NewPlugin {
    pub user_id: String,
    pub workspace_id: Option<Uuid>,
    pub manifest: PluginManifest,
    /// 新装时是否启用（API 默认 `true`；更新路径保留原值，不读这个字段）。
    pub enabled: bool,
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

    /// 换清单（版本 / 描述 / 正文），保留 `enabled` 与安装时间。不存在 → `NotFound`。
    async fn update_plugin(
        &self,
        user_id: &str,
        name: &str,
        plugin: NewPlugin,
    ) -> Result<Plugin, PluginStoreError>;

    async fn set_plugin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<Plugin, PluginStoreError>;

    /// 卸载；返回是否真的删掉了（`false` → 404）。
    async fn delete_plugin(&self, user_id: &str, name: &str) -> Result<bool, PluginStoreError>;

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

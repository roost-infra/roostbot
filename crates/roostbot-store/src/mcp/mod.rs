//! MCP 工作区级配置的存储接口。
//!
//! 边界（`docs/contracts/mcp.md` §2）：
//! - `McpServer.env_refs` / `header_refs` 里只有 **secret 名**，没有值；
//! - 值以 `ciphertext + fingerprint` 存在 `mcp_vault_secrets`，对外视图
//!   [`McpVaultSecret`] **不含 ciphertext**；
//! - 明文只存在于 API 进程里"请求体 → `SecretBox::seal`"之间，存储层拿不到它，
//!   也没有任何接口能把它读回来。
//!
//! 已知限制：[`McpStore::list_servers_for_user`] 的内存实现没有 `workspaces` 表可 join，
//! 只能返回全部工作区级 server；Postgres 实现按 `workspaces.user_id` 过滤，语义与契约一致。

pub mod binding;
pub mod memory;
pub mod pg;
pub mod snapshot;
pub mod user;

pub use binding::{
    BindingPreset, BindingSet, BindingSettings, BindingSource, BindingSplit, ResolvedTool,
    ToolBinding, ToolGroup, ToolKind, classify_tool, resolve_tool, split_tools,
};
pub use memory::MemoryMcpStore;
pub use pg::PgMcpStore;
pub use snapshot::{
    McpServerKey, McpSnapshotStore, MemoryMcpSnapshotStore, PgMcpSnapshotStore, SnapshotTool,
    SnapshotToolDraft, ToolSnapshot,
};
pub use user::{
    MAX_USER_SERVERS, MemoryUserMcpStore, PgUserMcpStore, UserMcpBinding, UserMcpServer,
    UserMcpServerDraft, UserMcpStore,
};

use std::fmt;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 单工作区的 MCP server 上限（`docs/contracts/mcp.md` §8 建议值 20）。
pub const MAX_SERVERS_PER_WORKSPACE: usize = 20;

/// 传输方式。与数据库的 `transport` 列一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    Stdio,
    Sse,
    Http,
}

impl McpTransport {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Sse => "sse",
            Self::Http => "http",
        }
    }

    /// 只接受契约里的三个值；其它一律 `None`（由 API 翻译成 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "stdio" => Some(Self::Stdio),
            "sse" => Some(Self::Sse),
            "http" => Some(Self::Http),
            _ => None,
        }
    }
}

impl fmt::Display for McpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 缓存下来的一条 MCP 工具。
///
/// `input_schema` 原样保存 server 给的 JSON Schema；5b 注入 `ToolSurface` 时直接使用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: serde_json::Value,
}

/// 一个工作区里的 MCP server 配置 + 发现结果缓存。
///
/// **只含引用，不含密钥值**：`env_refs` / `header_refs` 是 secret 名。
#[derive(Debug, Clone, PartialEq)]
pub struct McpServer {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_refs: Vec<String>,
    pub url: Option<String>,
    pub header_refs: Vec<String>,
    pub enabled: bool,
    pub tools: Vec<McpTool>,
    pub tools_synced_at: Option<String>,
    /// 哪个插件 fan-out 出来的（`None` = 用户自己配的）。
    ///
    /// 卸载 / 插件级启停按它定位行；MCP 的消费方（工具面、沙箱）不看这个字段。
    pub source_plugin: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 写入用的配置（时间戳、缓存由存储分配）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerDraft {
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_refs: Vec<String>,
    pub url: Option<String>,
    pub header_refs: Vec<String>,
    pub enabled: bool,
    /// `None` = 用户自己配的；`Some` = 插件 fan-out（写 provenance）。
    pub source_plugin: Option<String>,
}

/// vault 密钥的**对外视图**：只有名字与指纹。
///
/// 故意不包含 `ciphertext` 字段——任何序列化/`Debug` 都不会带出密文，
/// 更不会带出明文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpVaultSecret {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub fingerprint: String,
    pub created_at: String,
}

/// 配置变更是否需要撤销审批规则（`docs/contracts/mcp.md` §6）。
///
/// "允许 `foo` 跑某个命令，不等于允许它换一个命令跑"。`approval_rules` 表属于
/// 批次 3，尚未合并；判定逻辑先收敛在这里，批次 3 落地后由调用点接上删除。
/// `enabled` 不算能力变更（开关不换进程），不触发撤销。
#[must_use]
pub fn revokes_approval_rules(old: &McpServer, draft: &McpServerDraft) -> bool {
    old.transport != draft.transport
        || old.command != draft.command
        || old.args != draft.args
        || old.env_refs != draft.env_refs
        || old.url != draft.url
        || old.header_refs != draft.header_refs
}

#[derive(Debug, Error)]
pub enum McpStoreError {
    #[error("MCP server 不存在: {0}")]
    ServerNotFound(String),
    #[error("MCP server 已存在: {0}")]
    ServerExists(String),
    #[error("vault secret 不存在: {0}")]
    SecretNotFound(String),
    #[error("vault secret 已存在: {0}")]
    SecretExists(String),
    #[error("单个工作区的 MCP server 已达上限: {limit}")]
    TooManyServers { limit: usize },
    #[error("MCP 存储不可用: {0}")]
    Unavailable(String),
}

/// MCP 配置与密钥的存储接口。
///
/// 实现可以是 Postgres（生产）或内存（契约测试 / 无数据库开发）。
#[async_trait]
pub trait McpStore: Send + Sync + fmt::Debug {
    /// 建一个 server。超过 [`MAX_SERVERS_PER_WORKSPACE`] 时返回
    /// [`McpStoreError::TooManyServers`]。
    async fn create_server(
        &self,
        workspace_id: WorkspaceId,
        draft: McpServerDraft,
    ) -> Result<McpServer, McpStoreError>;

    /// 批量建 server，**整体原子**：要么全部落库，要么一条都不落。
    ///
    /// 用于 `POST .../import`。上限在批次内整体判断（`已有 + 本批 > 20` 即拒绝）。
    async fn create_servers(
        &self,
        workspace_id: WorkspaceId,
        drafts: Vec<McpServerDraft>,
    ) -> Result<Vec<McpServer>, McpStoreError>;

    /// 按名字排序列出工作区里的 server。
    async fn list_servers(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<McpServer>, McpStoreError>;

    async fn get_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<McpServer, McpStoreError>;

    /// 整条替换配置。**配置变更会清空工具缓存**（缓存过期策略见契约 §4）。
    async fn update_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        draft: McpServerDraft,
    ) -> Result<McpServer, McpStoreError>;

    async fn delete_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<(), McpStoreError>;

    /// 只改启停；不动工具缓存（开关不改变能力）。
    async fn set_enabled(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        enabled: bool,
    ) -> Result<McpServer, McpStoreError>;

    /// 写工具清单缓存（5b 的 discover 用；5a 的契约测试直接调它造缓存）。
    async fn set_tools(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        tools: Vec<McpTool>,
        synced_at: &str,
    ) -> Result<McpServer, McpStoreError>;

    /// 跨工作区汇总：当前用户的全部工作区。
    ///
    /// Postgres 实现 join `workspaces` 按 `user_id` 过滤；内存实现没有 workspaces
    /// 表，返回全部（仅限无数据库开发/测试）。
    async fn list_servers_for_user(&self, user_id: &str) -> Result<Vec<McpServer>, McpStoreError>;

    /// 写一个**新的** vault secret。已存在时返回
    /// [`McpStoreError::SecretExists`]（PUT 用 [`Self::update_secret`]）。
    async fn create_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<McpVaultSecret, McpStoreError>;

    /// 覆写已有 secret 的密文与指纹（名字不变）。
    async fn update_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<McpVaultSecret, McpStoreError>;

    async fn list_secrets(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<McpVaultSecret>, McpStoreError>;

    async fn delete_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<(), McpStoreError>;

    /// `env_refs` / `header_refs` 的校验用：引用的名字必须存在。
    async fn secret_exists(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<bool, McpStoreError>;

    // ---------------------------------------------------------------- 插件 provenance

    /// 某个插件 fan-out 出来的全部 server（含 `enabled = false` 的）。
    async fn list_servers_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
    ) -> Result<Vec<McpServer>, McpStoreError>;

    /// 卸载插件：删掉它 fan-out 的全部 server。返回受影响行数。
    async fn delete_servers_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
    ) -> Result<u64, McpStoreError>;

    /// 插件级启停：**不删行**，只翻 `enabled`。返回受影响行数。
    async fn set_enabled_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, McpStoreError>;
}

/// 统一的 RFC 3339 时间戳（毫秒精度，UTC）。
pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(transport: McpTransport) -> McpServer {
        McpServer {
            workspace_id: WorkspaceId::now(),
            name: "github".to_owned(),
            transport,
            command: Some("npx".to_owned()),
            args: vec!["-y".to_owned()],
            env_refs: vec!["GITHUB_TOKEN".to_owned()],
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            tools: Vec::new(),
            tools_synced_at: None,
            source_plugin: None,
            created_at: "2026-11-26T00:00:00.000Z".to_owned(),
            updated_at: "2026-11-26T00:00:00.000Z".to_owned(),
        }
    }

    fn draft(transport: McpTransport) -> McpServerDraft {
        McpServerDraft {
            name: "github".to_owned(),
            transport,
            command: Some("npx".to_owned()),
            args: vec!["-y".to_owned()],
            env_refs: vec!["GITHUB_TOKEN".to_owned()],
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            source_plugin: None,
        }
    }

    #[test]
    fn config_change_revokes_approvals_but_enabled_does_not() {
        let old = server(McpTransport::Stdio);
        assert!(
            !revokes_approval_rules(&old, &draft(McpTransport::Stdio)),
            "配置没变就不该撤销"
        );

        let mut toggled = draft(McpTransport::Stdio);
        toggled.enabled = false;
        assert!(!revokes_approval_rules(&old, &toggled), "启停不算能力变更");

        let mut switched = draft(McpTransport::Http);
        switched.url = Some("https://example.com/mcp".to_owned());
        assert!(
            revokes_approval_rules(&old, &switched),
            "换 transport 就是换能力"
        );

        let mut renamed_env = draft(McpTransport::Stdio);
        renamed_env.env_refs = vec!["OTHER_TOKEN".to_owned()];
        assert!(
            revokes_approval_rules(&old, &renamed_env),
            "换注入的密钥也是换能力"
        );
    }

    #[test]
    fn transport_round_trips_through_db_strings() {
        for transport in [McpTransport::Stdio, McpTransport::Sse, McpTransport::Http] {
            assert_eq!(McpTransport::parse(transport.as_str()), Some(transport));
        }
        assert_eq!(McpTransport::parse("grpc"), None);
    }
}

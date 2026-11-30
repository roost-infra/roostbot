//! MCP 工作区级配置的存储接口。
//!
//! 边界（`docs/contracts/mcp.md` §2）：
//! - `McpServer.env_refs` / `header_refs` 里只有 **secret 名**，没有值；
//! - 值以 `ciphertext + fingerprint` 存在 `user_vault_secrets`（**用户级**，
//!   0030 迁移起；工作区级 `mcp_vault_secrets` 只作为迁移期的只读旧表），
//!   对外视图 [`McpVaultSecret`] / [`UserVaultSecret`] **不含 ciphertext**；
//! - 明文只存在于 API 进程里"请求体 → `SecretBox::seal`"之间，存储层拿不到它，
//!   也没有任何接口能把它读回来。
//!
//! 为什么是用户级：同一用户的多个工作区读同一份凭据；工作区级会让"在 A 配过的
//! key"在 B 里不存在，而用户级 server 的 `env_refs` 天然跨工作区。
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
    DiscoveryErrorKind, DiscoveryRecord, DiscoverySnapshot, DiscoveryStatus, McpServerKey,
    McpSnapshotStore, MemoryMcpSnapshotHandle, MemoryMcpSnapshotStore, PgMcpSnapshotStore,
    SnapshotTool, SnapshotToolDraft, ToolSnapshot,
};
pub use user::{
    MAX_USER_SERVERS, MemoryUserMcpStore, PendingOAuthState, PgUserMcpStore, UserMcpBinding,
    UserMcpServer, UserMcpServerDraft, UserMcpStore,
};

use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 单工作区的 MCP server 上限（`docs/contracts/mcp.md` §8 建议值 20）。
pub const MAX_SERVERS_PER_WORKSPACE: usize = 20;

/// 单用户的 vault 密钥上限（与 dsalpa 的 `MAX_SECRETS_PER_USER` 对齐）。
pub const MAX_SECRETS_PER_USER: usize = 50;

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

/// server 在哪儿执行（issue #256 的 `placement` 列）。
///
/// `host`：控制面进程（http/sse 的 probe 与 egress 调用）；`sandbox`：工作区沙箱。
/// **stdio 的用户行只能是 `sandbox`**：宿主进程会读到 vendor token，远端沙箱也看不到
/// 宿主里的进程。由数据库的 `mcp_servers_stdio_sandbox` 约束兜底（见迁移 0073）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpPlacement {
    /// 控制面执行（默认；只允许非 stdio）。
    #[default]
    Host,
    /// 工作区沙箱执行（stdio 用户行必须选它）。
    Sandbox,
}

impl McpPlacement {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Sandbox => "sandbox",
        }
    }

    /// 只接受契约里的两个值；其它一律 `None`（由 API 翻译成 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "host" => Some(Self::Host),
            "sandbox" => Some(Self::Sandbox),
            _ => None,
        }
    }
}

impl fmt::Display for McpPlacement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 工具描述怎么进工具面（server 级；issue #254 的 `tool_exposure_mode` 列）。
///
/// 词表与 ADR 0032 的 workspace 级 `tool_exposure_mode` 一致：`summary` /
/// `detailed`。`compact`/`full` 是历史拼写，解析时归一，落库只存规范值。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolExposureMode {
    /// 描述压成首句 + 上限（见 `roostbot-api` 的 `SUMMARY_DESCRIPTION_CHARS`）。
    #[default]
    Summary,
    /// 服务端描述原样透传。
    Detailed,
}

impl McpToolExposureMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Detailed => "detailed",
        }
    }

    /// 只接受契约里的拼写；历史拼写归一。其它一律 `None`（由 API 翻译成 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "summary" | "compact" => Some(Self::Summary),
            "detailed" | "full" => Some(Self::Detailed),
            _ => None,
        }
    }
}

impl fmt::Display for McpToolExposureMode {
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
    /// 执行位置（issue #256 的 `placement`）：stdio 用户行必须是 `sandbox`。
    pub placement: McpPlacement,
    /// 探测 `tools/list` 时是否带密钥（issue #256 的 `discovery_uses_secrets`）。
    pub discovery_uses_secrets: bool,
    /// 进 prompt 的说明（issue #254 的 `description`）。给人看的注释不是它。
    pub description: String,
    /// 进 prompt 的指令（issue #254 的 `instruction`）。
    pub instruction: String,
    /// server 级工具暴露形态；`None` 的历史行按 [`McpToolExposureMode::Summary`]。
    pub tool_exposure_mode: McpToolExposureMode,
    /// 行级配置版本：配置列变化时 +1（Postgres 由触发器维护，内存实现同语义）。
    pub version: u64,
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
    /// 执行位置（issue #256）：stdio 必须 `sandbox`，http/sse 默认 `host`。
    pub placement: McpPlacement,
    /// 探测 `tools/list` 时是否带密钥（只影响发现，不影响工具缓存失效）。
    pub discovery_uses_secrets: bool,
    pub description: String,
    pub instruction: String,
    pub tool_exposure_mode: McpToolExposureMode,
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

/// **用户级** vault 密钥的存储视图：名字、指纹、描述、时间戳。
///
/// 与 [`McpVaultSecret`] 的区别只是没有 `workspace_id`——0030 起作用域是用户，
/// HTTP 契约沿用了旧的 workspace 字段，转换在 API 层做。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserVaultSecret {
    pub name: String,
    /// 明文的短指纹（`sha256:…`），**不是**收敛用的密文聚合指纹。
    pub fingerprint: String,
    pub description: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 一次 `vault_snapshot` 的结果：整库密文 + 密文聚合指纹。
///
/// 两者来自**同一条 SQL**（一个已提交状态），所以发布方可以用指纹判断
/// "我写出去的是不是当前库"。`Debug` 手写：密文不进日志。
#[derive(Clone, PartialEq, Eq)]
pub struct VaultSnapshot {
    /// `name -> ciphertext`（仍然是密文；解密只发生在 API 进程把它写进沙箱时）。
    pub ciphertexts: BTreeMap<String, Vec<u8>>,
    /// `md5(string_agg(name || ':' || md5(value), ',' order by name))`，空库为 `""`。
    pub fingerprint: String,
}

impl fmt::Debug for VaultSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSnapshot")
            .field("secrets", &self.ciphertexts.len())
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

/// 配置变更是否需要撤销审批规则（`docs/contracts/mcp.md` §6）。
///
/// "允许 `foo` 跑某个命令，不等于允许它换一个命令跑"。`approval_rules` 表属于
/// 批次 3，尚未合并；判定逻辑先收敛在这里，批次 3 落地后由调用点接上删除。
/// `enabled` 不算能力变更（开关不换进程），不触发撤销；`discovery_uses_secrets`
/// 只改变探测行为，也不触发；`placement`（host↔sandbox）换了执行位置 = 换了能力，
/// 触发撤销（issue #256）。
#[must_use]
pub fn revokes_approval_rules(old: &McpServer, draft: &McpServerDraft) -> bool {
    old.transport != draft.transport
        || old.command != draft.command
        || old.args != draft.args
        || old.env_refs != draft.env_refs
        || old.url != draft.url
        || old.header_refs != draft.header_refs
        || old.placement != draft.placement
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
    #[error("单个用户的 vault 密钥已达上限: {limit}")]
    TooManySecrets { limit: usize },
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

    // ------------------------------------------------- 版本 / builtin tombstone（P1）

    /// 工作区的 MCP 配置版本（issue #254）。
    ///
    /// 每次配置变更 +1（Postgres 由触发器在同一个事务里推进；内存实现同语义）。
    /// workspace 还没有行时返回 `0`——"没有版本"与"版本 0"在响应形状上不该分叉。
    async fn mcp_config_version(&self, workspace_id: WorkspaceId) -> Result<u64, McpStoreError>;

    /// 这个 workspace 里被显式禁用的内置 server 名（tombstone 行）。
    ///
    /// 内置 server 的定义来自部署清单；这里只回答"哪些在工作区被关掉了"。
    /// 行与用户 server 共用 `(workspace_id, name)` 唯一性，所以同名不会两条。
    async fn list_builtin_tombstones(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<String>, McpStoreError>;

    /// 写 / 清一个内置 server 的工作区级禁用状态。
    ///
    /// `disabled = true` 落一行 `source='builtin'` 的 tombstone（已存在则幂等）；
    /// `disabled = false` 删掉 tombstone（回到"跟随部署清单/账号开关"）。
    /// 状态真的变化时推进 [`Self::mcp_config_version`]。
    async fn set_builtin_disabled(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        transport: McpTransport,
        disabled: bool,
    ) -> Result<(), McpStoreError>;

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

    // ------------------------------------------------- 用户级 vault（0030 起）

    /// 写一个**新的**用户级 secret。已存在 → [`McpStoreError::SecretExists`]；
    /// 超过 [`MAX_SECRETS_PER_USER`] → [`McpStoreError::TooManySecrets`]。
    async fn create_user_secret(
        &self,
        user_id: &str,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
        description: &str,
    ) -> Result<UserVaultSecret, McpStoreError>;

    /// 覆写已有用户级 secret 的密文与指纹（名字 / 描述不变）。
    async fn update_user_secret(
        &self,
        user_id: &str,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<UserVaultSecret, McpStoreError>;

    async fn list_user_secrets(&self, user_id: &str)
    -> Result<Vec<UserVaultSecret>, McpStoreError>;

    async fn delete_user_secret(&self, user_id: &str, name: &str) -> Result<(), McpStoreError>;

    /// 用户级 `env_refs` / `header_refs` 的引用校验。
    async fn user_secret_exists(&self, user_id: &str, name: &str) -> Result<bool, McpStoreError>;

    /// **一条**查询同时取整库密文与聚合指纹（Postgres）；内存实现用等价的稳定
    /// 摘要。指纹只看 `name + ciphertext`：描述变更不推进它。
    async fn user_vault_snapshot(&self, user_id: &str) -> Result<VaultSnapshot, McpStoreError>;

    /// 只算聚合指纹，不解密（收敛循环用）。
    async fn user_vault_fingerprint(&self, user_id: &str) -> Result<String, McpStoreError>;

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
            placement: McpPlacement::Host,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary,
            version: 1,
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
            placement: McpPlacement::Host,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary,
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

        let mut moved = draft(McpTransport::Stdio);
        moved.placement = McpPlacement::Sandbox;
        assert!(
            revokes_approval_rules(&old, &moved),
            "换执行位置（host↔sandbox）是换能力"
        );

        let mut probe = draft(McpTransport::Stdio);
        probe.discovery_uses_secrets = true;
        assert!(
            !revokes_approval_rules(&old, &probe),
            "只改探测是否带密钥不撤销审批"
        );
    }

    /// 0030 迁移的内容断言：`cargo test` 不连数据库，但迁移是规格的一部分，
    /// 至少锁住"上卷到用户级 + 同名取最新 + 旧表保留"的 SQL 形状。
    #[test]
    fn user_vault_migration_upscopes_workspace_rows() {
        const MIGRATION: &str = include_str!("../../../roostbot-db/migrations/0030_user_vault.sql");
        for needle in [
            "create table user_vault_secrets",
            "primary key (user_id, name)",
            "insert into user_vault_secrets",
            "from mcp_vault_secrets",
            "join workspaces",
            "distinct on (w.user_id, s.name)",
            "order by w.user_id, s.name, s.created_at desc",
            "on conflict (user_id, name) do nothing",
        ] {
            assert!(
                MIGRATION.contains(needle),
                "0030 迁移缺少 {needle:?}；工作区级行必须上卷到 owner 用户并取最新"
            );
        }
        assert!(
            !MIGRATION.contains("drop table mcp_vault_secrets"),
            "旧表必须保留（回滚 = 密钥全丢）"
        );
    }

    /// 0060 迁移是规格的一部分：不连库也要锁住"列 + 唯一性 + 版本触发器"的形状。
    #[test]
    fn p1_migration_adds_columns_and_version_triggers() {
        const MIGRATION: &str =
            include_str!("../../../roostbot-db/migrations/0060_mcp_servers_p1.sql");
        for needle in [
            "add column mcp_config_version",
            "add column source text not null default 'user'",
            "add column description text not null default ''",
            "add column instruction text not null default ''",
            "add column tool_exposure_mode text not null default 'summary'",
            "add column version bigint not null default 1",
            "check (source in ('builtin', 'user'))",
            "check (tool_exposure_mode in ('summary', 'detailed'))",
            "mcp_servers_builtin_tombstone",
            "source = 'user'",
            "mcp_servers_transport_shape",
            "mcp_servers_builtin_by_workspace",
            "create trigger mcp_servers_touch_version",
            "create trigger mcp_builtin_enabled_touch_version",
        ] {
            assert!(MIGRATION.contains(needle), "0060 迁移缺少 {needle:?}");
        }
    }

    /// 0073 迁移是规格的一部分：不连库也要锁住"位置/发现缓存列 + 不变量 + 触发器口径"。
    #[test]
    fn p3_migration_adds_placement_discovery_cache_and_version_trigger() {
        const MIGRATION: &str =
            include_str!("../../../roostbot-db/migrations/0073_mcp_p3_discovery.sql");
        for needle in [
            "add column placement text not null default 'host'",
            "add column discovery_uses_secrets boolean not null default false",
            "check (placement in ('host', 'sandbox'))",
            "mcp_servers_stdio_sandbox",
            "source = 'builtin'",
            "placement = 'sandbox'",
            // 既有 stdio 用户行必须先回填，否则 check 会在已有数据的库上加不上。
            "set placement = 'sandbox'",
            "add column read_only boolean not null default false",
            "create table mcp_discovery_snapshots",
            "check (status in ('ok', 'error'))",
            "'missing_dependency', 'credentials', 'network', 'protocol', 'timeout', 'other'",
            "check (tool_count >= 0)",
            "create or replace function mcp_servers_touch_version",
            "old.placement, old.discovery_uses_secrets",
            "new.placement, new.discovery_uses_secrets",
            "delete from _sqlx_migrations where version = 73",
        ] {
            assert!(MIGRATION.contains(needle), "0073 迁移缺少 {needle:?}");
        }
    }

    #[test]
    fn placement_round_trips_through_db_strings() {
        for placement in [McpPlacement::Host, McpPlacement::Sandbox] {
            assert_eq!(McpPlacement::parse(placement.as_str()), Some(placement));
        }
        assert_eq!(McpPlacement::parse("local"), None);
        assert_eq!(McpPlacement::default().as_str(), "host");
    }

    #[test]
    fn tool_exposure_mode_normalizes_legacy_spellings() {
        for raw in ["summary", "compact"] {
            assert_eq!(
                McpToolExposureMode::parse(raw),
                Some(McpToolExposureMode::Summary)
            );
        }
        for raw in ["detailed", "full"] {
            assert_eq!(
                McpToolExposureMode::parse(raw),
                Some(McpToolExposureMode::Detailed)
            );
        }
        assert_eq!(McpToolExposureMode::parse("all"), None);
        assert_eq!(McpToolExposureMode::default().as_str(), "summary");
    }

    #[test]
    fn transport_round_trips_through_db_strings() {
        for transport in [McpTransport::Stdio, McpTransport::Sse, McpTransport::Http] {
            assert_eq!(McpTransport::parse(transport.as_str()), Some(transport));
        }
        assert_eq!(McpTransport::parse("grpc"), None);
    }
}

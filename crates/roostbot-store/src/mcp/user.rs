//! 用户级 MCP（跨工作区，`scope='user'`）与内置服务的每用户开关。批次 5b。
//!
//! 与工作区级 [`super::McpStore`] 的分工：
//! - [`McpStore`] 管 `scope='workspace'` 的行（0007 的既有语义，**本批次不改**）；
//! - [`UserMcpStore`] 管 `scope='user'` 的行 + `mcp_builtin_enabled`。
//!
//! 两张面共用 `mcp_servers` 表，靠 `scope` 判别式分开（见迁移 `0027_user_mcp.sql`）。
//! 用户级行**不绑定任何工作区**：`workspace_id is null`，`user_id` 非空；是否进入
//! 某个工作区的可见列表由 `new_workspaces` 决定（`GET /workspaces/{id}/mcp/servers`
//! 返回"工作区自有 + `new_workspaces=true` 的用户级"的并集）。
//!
//! 与 dsalpha 的差异（诚实记录）：dsalpha 的用户级 server 是账号级的
//! `enabled_in_new_workspaces` + 每工作区覆盖标记，且 OAuth 凭据也在账号级；
//! 本仓库的 vault 仍是**工作区级**，所以用户级 server 的 secret 引用只能按
//! "该用户在任一工作区里存在这个名字"校验——继承到另一个工作区时若那边没有
//! 同名 secret，运行期会解析失败。这是本批次刻意的取舍（不新增用户级 vault）。

pub mod memory;
pub mod pg;

pub use memory::MemoryUserMcpStore;
pub use pg::PgUserMcpStore;

use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;

use super::{McpStoreError, McpTool, McpTransport};

/// 单个用户的用户级 MCP server 上限（与工作区级相同的 20，契约 §8）。
pub const MAX_USER_SERVERS: usize = 20;

/// 一个用户级 MCP server 配置 + 工具缓存。**只含 secret 引用，不含值**。
#[derive(Debug, Clone, PartialEq)]
pub struct UserMcpServer {
    pub user_id: String,
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_refs: Vec<String>,
    pub url: Option<String>,
    pub header_refs: Vec<String>,
    pub enabled: bool,
    /// 之后新建的工作区是否自动带上它。只影响新工作区，不回溯已有工作区。
    pub new_workspaces: bool,
    /// 执行位置（issue #256 的 `placement`）：stdio 用户行必须是 `sandbox`。
    pub placement: super::McpPlacement,
    /// 探测 `tools/list` 时是否带密钥（issue #256 的 `discovery_uses_secrets`）。
    pub discovery_uses_secrets: bool,
    /// 进 prompt 的说明 / 指令（issue #254 的 `description` / `instruction`）。
    pub description: String,
    pub instruction: String,
    /// server 级工具暴露形态（summary|detailed）。
    pub tool_exposure_mode: super::McpToolExposureMode,
    /// 行级配置版本（配置列变化 +1）。
    pub version: u64,
    pub tools: Vec<McpTool>,
    pub tools_synced_at: Option<String>,
    /// 第三方 OAuth 的**加密**配置（`provider_config.oauth`）。
    ///
    /// 里面只有 `SecretBox` 封装后的密文（`v1:<nonce>:<ct>`）与端点/客户端 id
    /// 这类非秘密元数据；明文 access/refresh token 与 client secret 从不入库，
    /// 也**从不**进任何响应视图（`GET /mcp/servers` 的序列化形状里没有这个字段）。
    pub provider_config: Value,
    pub created_at: String,
    pub updated_at: String,
}

/// 写入用的用户级配置（时间戳、缓存由存储分配）。
#[derive(Debug, Clone, PartialEq)]
pub struct UserMcpServerDraft {
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_refs: Vec<String>,
    pub url: Option<String>,
    pub header_refs: Vec<String>,
    pub enabled: bool,
    pub new_workspaces: bool,
    /// 执行位置（issue #256）：stdio 必须 `sandbox`，http/sse 默认 `host`。
    pub placement: super::McpPlacement,
    /// 探测 `tools/list` 时是否带密钥（只影响发现，不清工具缓存）。
    pub discovery_uses_secrets: bool,
    pub description: String,
    pub instruction: String,
    pub tool_exposure_mode: super::McpToolExposureMode,
}

/// `PATCH .../binding` 的写入：`None` = 该组引用不动。
///
/// "binding" 就是**vault 引用**（`env_refs` / `header_refs` 里的 secret 名），
/// 不是新的存储列：值永远在 vault 里，用户级行只存名字。存在性校验在 API 层做
/// （不存在 → 400 `secret_not_found`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserMcpBinding {
    pub env_refs: Option<Vec<String>>,
    pub header_refs: Option<Vec<String>>,
}

/// 一次待完成的 MCP OAuth 授权（`mcp_oauth_pending` 一行）。
///
/// **不是** token：只有 CSRF 用的 `state`、PKCE 的 `code_verifier` 与回跳信息。
/// `claim_pending_oauth` 是**单次认领**（原子地把 `consumed_at` 写上），所以同一个
/// state 只能换一次 code；过期 / 未知 / 重放都由它返回 `None`，API 统一翻成
/// `oauth_state_invalid`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOAuthState {
    pub state: String,
    pub user_id: String,
    pub server_name: String,
    pub redirect_uri: String,
    pub return_to: Option<String>,
    /// PKCE S256 的原文（短命、一次性；不是凭据）。
    pub code_verifier: String,
    pub created_at: String,
    pub expires_at: String,
}

/// 用户级 MCP 存储接口。
///
/// 错误复用 [`McpStoreError`]（`ServerNotFound` / `ServerExists` / `TooManyServers`
/// / `Unavailable`），这样 API 的错误映射与工作区级只有一套。
#[async_trait]
pub trait UserMcpStore: Send + Sync + std::fmt::Debug {
    /// 批量建用户级 server，**整体原子**：任一条重名/越界都不落库。
    async fn create_servers(
        &self,
        user_id: &str,
        drafts: Vec<UserMcpServerDraft>,
    ) -> Result<Vec<UserMcpServer>, McpStoreError>;

    /// 建单个（`import` 之外的单条创建）。
    async fn create_server(
        &self,
        user_id: &str,
        draft: UserMcpServerDraft,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut created = self.create_servers(user_id, vec![draft]).await?;
        created.pop().ok_or_else(|| {
            McpStoreError::Unavailable("批量创建用户级 MCP server 返回了空结果".to_owned())
        })
    }

    /// 该用户全部用户级 server（按名字排序）。
    async fn list_servers(&self, user_id: &str) -> Result<Vec<UserMcpServer>, McpStoreError>;

    /// `new_workspaces = true` 的用户级 server：工作区列表的"继承"部分（含停用的，
    /// 让 UI 还能看到并重新开启它）。
    async fn list_inherited_servers(
        &self,
        user_id: &str,
    ) -> Result<Vec<UserMcpServer>, McpStoreError>;

    async fn get_server(&self, user_id: &str, name: &str) -> Result<UserMcpServer, McpStoreError>;

    /// 整条替换配置。**配置变更会清空工具缓存**（契约 §4）。
    async fn update_server(
        &self,
        user_id: &str,
        name: &str,
        draft: UserMcpServerDraft,
    ) -> Result<UserMcpServer, McpStoreError>;

    async fn delete_server(&self, user_id: &str, name: &str) -> Result<(), McpStoreError>;

    /// 只改启停；不动工具缓存（开关不改变能力）。
    async fn set_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<UserMcpServer, McpStoreError>;

    /// 是否自动带入之后新建的工作区。
    async fn set_new_workspaces(
        &self,
        user_id: &str,
        name: &str,
        new_workspaces: bool,
    ) -> Result<UserMcpServer, McpStoreError>;

    /// 改 vault 引用（不换进程/端点，所以**不清工具缓存**）。
    async fn set_binding(
        &self,
        user_id: &str,
        name: &str,
        binding: UserMcpBinding,
    ) -> Result<UserMcpServer, McpStoreError>;

    /// 写工具清单缓存（`discover` 在 5b 落地后由 runner 回填；测试直接调它造缓存）。
    async fn set_tools(
        &self,
        user_id: &str,
        name: &str,
        tools: Vec<McpTool>,
        synced_at: &str,
    ) -> Result<UserMcpServer, McpStoreError>;

    /// 内置服务的每用户开关（只返回"有显式状态"的名字；缺省 = 启用）。
    async fn builtin_enabled(&self, user_id: &str)
    -> Result<BTreeMap<String, bool>, McpStoreError>;

    /// 幂等写内置服务开关。
    async fn set_builtin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<(), McpStoreError>;

    // ------------------------------------------------------- 第三方 OAuth（0039 起）

    /// 覆盖 server 行上的 `provider_config`（OAuth 客户端配置与加密 token 都在这）。
    ///
    /// 只碰这一个列：transport / url / 工具缓存都不动，所以换 token 不会把快照打掉。
    async fn set_provider_config(
        &self,
        user_id: &str,
        name: &str,
        provider_config: Value,
    ) -> Result<UserMcpServer, McpStoreError>;

    /// 落一条待授权 state。`state` 主键冲突 = `Unavailable`（随机 32 字节，实际不会）。
    async fn create_pending_oauth(&self, pending: PendingOAuthState) -> Result<(), McpStoreError>;

    /// **原子单次认领**：只有未过期且未消费的 state 能返回 `Some`，并在同一语句里
    /// 写入 `consumed_at`。过期 / 未知 / 已用一律 `None`（调用方统一 400
    /// `oauth_state_invalid`，不泄露是哪一种）。
    async fn claim_pending_oauth(
        &self,
        state: &str,
    ) -> Result<Option<PendingOAuthState>, McpStoreError>;

    /// 清掉一条 state（换取 token 失败时用，避免留下可重放的半成品）。
    async fn delete_pending_oauth(&self, state: &str) -> Result<(), McpStoreError>;
}

/// 配置变更是否要清工具缓存（换 transport/command/args/url/引用/执行位置 = 换能力）。
///
/// `enabled` / `new_workspaces` / `discovery_uses_secrets` 不算能力变更：前者只是
/// 开关，后者只改探测是否带密钥（版本仍会 +1，见各实现的 update_server）。
pub(crate) fn user_config_changed(old: &UserMcpServer, draft: &UserMcpServerDraft) -> bool {
    old.transport != draft.transport
        || old.command != draft.command
        || old.args != draft.args
        || old.env_refs != draft.env_refs
        || old.url != draft.url
        || old.header_refs != draft.header_refs
        || old.placement != draft.placement
}

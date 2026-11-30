//! MCP 工具快照与绑定设置。
//!
//! 为什么快照是**独立表**而不是继续塞 `mcp_servers.tools` jsonb：
//! - 绑定是**每个工具**一条（`unique (server_id, folded_name)`），jsonb 里没法
//!   在库层保证"折叠后一个工具只有一条绑定"；
//! - T3 生成 overlay、T4 注入直接工具面都是按工具查询（`binding in ('direct','both')`），
//!   逐行读取比在应用层解一个大数组更直接；
//! - 零工具的快照与"从未同步过"要能区分：表里有没有行就是答案，jsonb 的
//!   `tools = '[]'` 两者同形。
//!
//! `server_id` 指向 `mcp_servers.id`（迁移 `0029` 新加的主键）。`mcp_servers`
//! 原有查询全部按 `(workspace_id, name)` / `(user_id, name)` 走部分唯一索引，
//! 加 `id` 主键不改变它们；快照只认稳定 id，server 改名/改作用域不会把快照接错。
//!
//! 绑定列是**同步时物化**的解析结果：写快照与改绑定设置都在同一个事务里按
//! [`resolve_tool`] 重算，所以库里的 `binding` 与接口算出来的一致。T3 接上 vendor
//! 组之后，重算要带上组（当前 v1 没有组，统一 `None`）。

pub mod memory;
pub mod pg;

pub use memory::{MemoryMcpSnapshotHandle, MemoryMcpSnapshotStore};
pub use pg::PgMcpSnapshotStore;

use std::fmt;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_core::mcp::fold_tool_name;
use serde_json::Value;

use super::McpStoreError;
use super::binding::ToolBinding;
use super::binding::{BindingSettings, classify_tool, resolve_tool};

/// 快照属于哪个 server——与 `mcp_servers` 的两条部分唯一索引一一对应。
///
/// 不用 `id` 作为公开键：调用方（handler / T3）手里只有路由参数
/// `(workspace_id, name)` 或 `(user_id, name)`；id 只在存储层内部解析。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpServerKey {
    Workspace {
        workspace_id: WorkspaceId,
        name: String,
    },
    User {
        user_id: String,
        name: String,
    },
}

impl McpServerKey {
    #[must_use]
    pub fn workspace(workspace_id: WorkspaceId, name: impl Into<String>) -> Self {
        Self::Workspace {
            workspace_id,
            name: name.into(),
        }
    }

    #[must_use]
    pub fn user(user_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::User {
            user_id: user_id.into(),
            name: name.into(),
        }
    }

    /// server 名（错误信息 / 日志用）。
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Workspace { name, .. } | Self::User { name, .. } => name,
        }
    }
}

impl fmt::Display for McpServerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace { workspace_id, name } => write!(f, "{workspace_id}/{name}"),
            Self::User { user_id, name } => write!(f, "user {user_id}/{name}"),
        }
    }
}

/// 写入快照的一条工具（`binding` 由存储层按当前设置解析，不由调用方提供）。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotToolDraft {
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// 工具自报的只读提示（MCP 的 `readOnlyHint`；issue #256）。
    ///
    /// summary 暴露模式据此标出只读，所以是快照的一部分：重写快照时不在库里的
    /// 旧值会随行删除，不靠应用层记忆。
    pub read_only: bool,
}

impl SnapshotToolDraft {
    /// 默认 `read_only = false`（没有 readOnlyHint = 不声明只读）。
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            schema,
            read_only: false,
        }
    }

    /// 带上只读标记（builder；`new(..).with_read_only(true)`）。
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

/// 读出快照的一条工具：名字 + schema + **折叠名** + **物化的绑定**。
///
/// `folded_name` 读的是库里的列（唯一键），不在读路径上重算：折叠规则若升级，
/// 重算的结果与唯一索引约束的键可能不一致，那正是"两条同名工具各有一条绑定"的来源。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotTool {
    pub name: String,
    pub folded_name: String,
    pub description: String,
    pub schema: Value,
    pub binding: ToolBinding,
    /// 工具自报的只读提示（MCP `readOnlyHint`；issue #256）。
    pub read_only: bool,
}

/// 一个 server 的完整快照。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolSnapshot {
    pub tools: Vec<SnapshotTool>,
    /// 所有行共享的同一次同步时间；没有行时为 `None`（= 从未同步过）。
    pub synced_at: Option<String>,
}

impl ToolSnapshot {
    /// 有快照行才算同步过。零工具但同步过的情况 v1 不区分（见模块文档）。
    #[must_use]
    pub fn is_synced(&self) -> bool {
        self.synced_at.is_some()
    }
}

/// 一次发现的状态（`mcp_discovery_snapshots.status`，issue #256）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoveryStatus {
    /// 握手成功，工具行已重写。
    Ok,
    /// 握手失败；工具行已清空，只留错误分类与消息。
    Error,
}

impl DiscoveryStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }

    /// 只接受库里的两个值；其它一律 `None`（读路径按 Unavailable 处理）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ok" => Some(Self::Ok),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

impl fmt::Display for DiscoveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 发现失败的分类（`error_kind`，issue #256 的"启动/发现/调用失败分类"）。
///
/// 词表刻意保持小而稳定：观测与重试策略按它分流，自由文本只进 `error_message`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoveryErrorKind {
    /// 依赖缺失（例如 sandbox 里没装 npx/uv）。
    MissingDependency,
    /// 凭据缺失/失效。
    Credentials,
    /// 网络不可达/超时之外的连接错误。
    Network,
    /// 协议错误（JSON-RPC 形状不对、`tools/list` 缺 result）。
    Protocol,
    /// 超时。
    Timeout,
    /// 其余（分类器不认识的上游错误）。
    Other,
}

impl DiscoveryErrorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingDependency => "missing_dependency",
            Self::Credentials => "credentials",
            Self::Network => "network",
            Self::Protocol => "protocol",
            Self::Timeout => "timeout",
            Self::Other => "other",
        }
    }

    /// 只接受契约里的拼写；其它一律 `None`。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "missing_dependency" => Some(Self::MissingDependency),
            "credentials" => Some(Self::Credentials),
            "network" => Some(Self::Network),
            "protocol" => Some(Self::Protocol),
            "timeout" => Some(Self::Timeout),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

impl fmt::Display for DiscoveryErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个 server 的发现缓存（`mcp_discovery_snapshots` 一行）。
///
/// 成功与失败**共用一行**：同一时刻只有一个结论，读者不需要判断"工具行和错误行
/// 哪个更新"。`server_name`/`server_version` 来自 server 的 `initialize` 应答，
/// 失败时为空（没有握手就没有这两个值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverySnapshot {
    /// 发现输入的指纹（命中就不重复握手）。
    pub fingerprint: String,
    pub status: DiscoveryStatus,
    /// 仅 `status = Error` 时有值。
    pub error_kind: Option<DiscoveryErrorKind>,
    /// 给日志/详情页的错误消息（不参与判断）。
    pub error_message: String,
    pub server_name: String,
    pub server_version: String,
    /// 本次发现写下的工具行数；失败为 0。
    pub tool_count: u32,
    /// RFC 3339（UTC、毫秒）；成功时同时是工具行的 `synced_at`。
    pub discovered_at: String,
}

/// 写入一次发现的结果：`Ok` 会整批替换工具行，`Error` 只清工具行并记错误。
#[derive(Debug, Clone, PartialEq)]
pub enum DiscoveryRecord {
    /// 握手成功。`tools` 的 `binding` 由实现按当前绑定设置物化，`read_only` 原样落库。
    Ok {
        fingerprint: String,
        server_name: String,
        server_version: String,
        tools: Vec<SnapshotToolDraft>,
    },
    /// 握手失败。**工具行会被清空**——宁可不暴露工具，也不暴露上一轮的半套缓存。
    Error {
        fingerprint: String,
        kind: DiscoveryErrorKind,
        message: String,
    },
}

/// 工具快照 + server 行上的绑定设置的存储接口。
///
/// 与 [`super::McpStore`] / [`super::UserMcpStore`] 分开：那两者管配置行的生命周期，
/// 这里管"发现结果 + 工具级策略"。两张面（工作区/用户）共用同一张快照表，
/// 靠 [`McpServerKey`] 区分，所以只需要一个实现、一个 `Stores` 字段。
#[async_trait]
pub trait McpSnapshotStore: Send + Sync + fmt::Debug {
    /// 整批替换一个 server 的工具快照（先删后插，同一事务）。
    ///
    /// 折叠后同名的多个拼写收敛成一条（输入顺序后到的赢）；折叠为空的工具名
    /// 没有身份，直接丢弃。`binding` 由实现按当前 `binding_settings` 解析。
    async fn replace_snapshot(
        &self,
        key: &McpServerKey,
        tools: Vec<SnapshotToolDraft>,
        synced_at: &str,
    ) -> Result<ToolSnapshot, McpStoreError>;

    /// 当前快照；从未同步过返回空 [`ToolSnapshot`]（`synced_at == None`）。
    ///
    /// server 是否存在由调用方先查（`get_server`），这里不重复 404。
    async fn snapshot(&self, key: &McpServerKey) -> Result<ToolSnapshot, McpStoreError>;

    /// 当前发现缓存；从未发现过返回 `None`（与"发现成功但零工具"区分开）。
    async fn discovery(
        &self,
        key: &McpServerKey,
    ) -> Result<Option<DiscoverySnapshot>, McpStoreError>;

    /// 写一次发现结果（issue #256）。语义：
    ///
    /// - `DiscoveryRecord::Ok`：在**同一事务**里整批替换工具行（`read_only` 原样
    ///   落库，`binding` 按当前绑定设置物化），并 upsert 缓存行（`tool_count` =
    ///   去重后的行数，`discovered_at = now()`）；
    /// - `DiscoveryRecord::Error`：同一事务里清空工具行，upsert 错误行
    ///   （`tool_count = 0`，`error_kind` 必填）。
    ///
    /// 返回**读回**的缓存行：`discovered_at` 由存储分配，调用方不该自己猜。
    async fn record_discovery(
        &self,
        key: &McpServerKey,
        record: DiscoveryRecord,
    ) -> Result<DiscoverySnapshot, McpStoreError>;

    /// server 行上的绑定设置；未设置/不存在都返回默认值（全 `ptc`）。
    async fn binding_settings(&self, key: &McpServerKey) -> Result<BindingSettings, McpStoreError>;

    /// 写绑定设置，并在同一事务里按新设置重算每条快照行的 `binding`。
    ///
    /// 写入前的合法性（override 的值是否被允许集合钳掉）由 API 层用
    /// [`super::binding::resolve_tool`] 校验——存储层不替用户改主意。
    async fn set_binding_settings(
        &self,
        key: &McpServerKey,
        settings: BindingSettings,
    ) -> Result<BindingSettings, McpStoreError>;
}

/// 按当前设置重算一条工具的物化绑定。
///
/// v1 没有组：`group = None`，`kind` 走 [`classify_tool`]。T3 接 vendor 策略时
/// 这个函数是唯一需要扩展的物化点。
pub(crate) fn materialized_binding(name: &str, settings: &BindingSettings) -> ToolBinding {
    resolve_tool(name, settings, None, classify_tool(name)).binding
}

/// 折叠后同名收敛 + 丢弃空折叠名；返回 `(folded_name, draft)`，按折叠名排序
/// （落库/响应顺序确定）。折叠名随之交给存储层——这是写入时算一次的**唯一**时点。
pub(crate) fn normalize_drafts(tools: Vec<SnapshotToolDraft>) -> Vec<(String, SnapshotToolDraft)> {
    let mut by_folded = std::collections::BTreeMap::new();
    for tool in tools {
        let folded = fold_tool_name(&tool.name);
        if folded.is_empty() {
            continue;
        }
        by_folded.insert(folded, tool);
    }
    by_folded.into_iter().collect()
}

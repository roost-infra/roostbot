//! T4：直接工具面——把 `direct` / `both` 绑定的 MCP 工具做成模型的 **JSON 工具**。
//!
//! # 为什么 direct 只对 remote（http/sse）成立
//!
//! 沙箱路径（`ptc`）在**沙箱里**起 stdio 进程：控制面手里没有那个进程，也不该有
//! （它跑在沙箱的隔离环境里，环境变量/工作目录都属于沙箱）。直接路径是**控制面
//! 自己发一次 JSON-RPC**：它需要一个控制面能拨到的地址。stdio server 没有地址，
//! 控制面唯一的入口是沙箱里的 wrapper——那正是 `ptc` 这条路。所以：
//!
//! - `http` / `sse`：控制面可以直连（v1 直连 vendor；T5 合并后改走 relay）；
//!   `sse` 与沙箱客户端同口径，按 streamable HTTP 发 POST——只支持旧式
//!   "GET 事件流 + 另一个 message endpoint" 的 server 会拿到稳定的 `transport`
//!   错误（这一层等 T5 的 relay 会话一起补，不在 v1 假装支持）；
//! - `stdio`：控制面起不了这个进程，绑成 `direct`（或 `both` 的 direct 半边）
//!   只能降级：工具不进工具面，`WARN` 里带稳定 code [`McpDirectError::DirectRequiresRemote`]
//!   （409 `direct_requires_remote`）。`both` 的 wrapper 半边仍然可用。
//!
//! dsalpa 的 `tool_binding.py` 把同一件事写在 `relayable` 字段的注释里：
//! "The relay dials streamable HTTP, so every other transport (stdio, which has no
//! URL by construction …) leaves it nothing to reach, and the direct path cannot
//! exist for such a row however it or its group is configured."
//!
//! # 调用路径（v1：直连；T5 合并后换 relay）
//!
//! 本文件里**所有 HTTP 都经过 [`McpDirectTool::post`]**（唯一出口）。T5 的
//! `/v1/egress/{grant}` 就位后，只需要把 `RpcEndpoint` 的 URL/header 换成
//! "宿主 loopback relay + relay JWT"，`tools/call` 的 JSON-RPC 形状不变。v1 不直连
//! 沙箱里的 MCP 客户端（那是 `ptc` 的路），也不建 per-run relay 会话：一次 typed
//! call = 一次 `initialize` + 一次 `tools/call`（两步都是 JSON-RPC over HTTP）。
//! dsalpa 在 run 内复用 relay 会话（`direct_tools.py` 的 `drive`），我们等 T5 的
//! 会话生命周期一起搬。
//!
//! # 边界
//!
//! - 工具名 `<server>__<tool>`：非法字符规范化（`[A-Za-z0-9_-]`，长度 ≤ 64），
//!   折叠后判重（与 T1 的 [`roostbot_core::mcp::fold_tool_name`] 同一套语义）；
//! - 结果 > 256 KiB 落 `<ws>/.roostbot/mcp-results/`，只回相对路径（与 T2/PTC 一致）；
//! - 错误带稳定 code：`tool_not_found` / `transport` / `server_error` /
//!   `direct_requires_remote` / `mcp_direct_unconfigured`。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::WorkspaceId;
use roostbot_core::mcp::fold_tool_name;
use roostbot_store::{
    Bot, McpPlacement, McpServerKey, McpSnapshotStore, McpToolExposureMode, McpTransport,
    SnapshotTool, split_tools,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::bot_resolver::TurnTools;
use crate::state::AppState;

/// 工具名里 server 与 tool 的分隔符（与契约 `/` 的命名一致：`<server>__<tool>`）。
pub const TOOL_NAME_SEPARATOR: &str = "__";
/// 模型 provider 对工具名的最严限制（OpenAI 系 64，字符集 `[A-Za-z0-9_-]`）。
pub const MAX_TOOL_NAME_LEN: usize = 64;
/// 单次结果上限：超过就落盘，只回路径（与 T2 的 `RESULT_MAX_BYTES` / PTC 一致）。
pub const RESULT_MAX_BYTES: usize = 256 * 1024;
/// 大结果落盘目录（相对工作区根；`read_file` 能读到）。
pub const MCP_RESULTS_RELPATH: &str = ".roostbot/mcp-results";
/// MCP 客户端上报的协议版本（与沙箱客户端 `mcp_client.py` 一致）。
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// 单次 `tools/call` 的墙钟。
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// 建会话（`initialize`）的墙钟。
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// `notifications/initialized` 的墙钟（不要求回复，不值得等 30s）。
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// 单条 JSON-RPC 回复的读取上限，防服务端刷屏把控制面 OOM。
const REPLY_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 反代/协议自用的请求头，配置里不许覆盖（与沙箱客户端同一张表）。
const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "content-length",
    "content-type",
    "host",
    "mcp-protocol-version",
    "mcp-session-id",
];

// ------------------------------------------------------------------ 稳定错误

/// 直接调用失败的稳定分类。
///
/// 每个变体都有 [`Self::code`]（模型/前端读）与 [`Self::status`]（HTTP 面读）。
/// dsalpa 把这些散在 `MCPToolError` 的消息字符串里；我们单独列出来，避免
/// "从自由文本里再解析一次 code"。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpDirectError {
    /// 快照里已经没有这个工具（被重新同步掉了 / 绑定改走了 ptc）。
    #[error("工具不在服务端清单里: {0}")]
    ToolNotFound(String),
    /// 绑成 direct 的 stdio server：控制面拨不到它（409）。
    #[error("server {server} 是 stdio 传输；direct 只对 remote（http/sse）成立")]
    DirectRequiresRemote { server: String },
    /// remote server 的 placement=sandbox：调用必须发生在沙箱里，控制面不拨它
    /// （issue #256；409 `placement_sandbox`）。
    #[error("server {server} 的 placement=sandbox；direct 只在 host 放置下成立")]
    NotHostPlacement { server: String },
    /// 网络/协议层失败（连不上、超时、非 2xx、回复不是 JSON）。
    #[error("transport: {0}")]
    Transport(String),
    /// 服务端回了 JSON-RPC error / 缺 result（502）。
    #[error("server_error: {0}")]
    ServerError(String),
    /// remote server 没有可拨的地址（503 `mcp_direct_unconfigured`）。
    #[error("server {server} 没有可拨的远端地址: {reason}")]
    Unconfigured { server: String, reason: String },
    /// 折叠后两个工具重名：后者跳过（409）。
    #[error("工具名折叠后冲突: {0}")]
    ToolNameConflict(String),
    /// 读工具快照失败（503）。
    #[error("工具快照存储不可用: {0}")]
    Store(String),
    /// 读 / 解封 vault 凭据失败（503）。
    #[error("vault 凭据不可用: {0}")]
    Vault(String),
}

impl McpDirectError {
    /// 稳定的机器可读 code（模型与前端按它分支）。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ToolNotFound(_) => "tool_not_found",
            Self::DirectRequiresRemote { .. } => "direct_requires_remote",
            Self::NotHostPlacement { .. } => "placement_sandbox",
            Self::Transport(_) => "transport",
            Self::ServerError(_) => "server_error",
            Self::Unconfigured { .. } => "mcp_direct_unconfigured",
            Self::ToolNameConflict(_) => "tool_name_conflict",
            Self::Store(_) => "store_unavailable",
            Self::Vault(_) => "vault_unavailable",
        }
    }

    /// HTTP 面该用的状态码（本模块的工具调用不直接回 HTTP，但装配/诊断端点会）。
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::ToolNotFound(_) => 404,
            Self::DirectRequiresRemote { .. }
            | Self::NotHostPlacement { .. }
            | Self::ToolNameConflict(_) => 409,
            Self::Transport(_) | Self::ServerError(_) => 502,
            Self::Unconfigured { .. } | Self::Store(_) | Self::Vault(_) => 503,
        }
    }
}

impl From<McpDirectError> for ToolError {
    fn from(err: McpDirectError) -> Self {
        Self::coded(err.code(), err.to_string())
    }
}

/// 一条没能进工具面的工具（或整个 server），带稳定 code。
///
/// 装配是 best-effort：一个 server 配错了不该让整回合没有工具面。调用方只记日志；
/// 接口层（未来的 `direct_tools` 摘要）可以原样回这些 code。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectSkip {
    pub server: String,
    /// `None` = 整个 server 被跳过（transport / 地址 / 凭据问题）。
    pub tool: Option<String>,
    pub error: McpDirectError,
}

impl DirectSkip {
    /// 稳定 code（转发 [`McpDirectError::code`]）。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.error.code()
    }

    /// 稳定 HTTP 状态码。
    #[must_use]
    pub const fn status(&self) -> u16 {
        self.error.status()
    }
}

/// 一次装配的结果：能进工具面的工具 + 被跳过的条目。
#[derive(Debug, Default)]
pub struct DirectSurface {
    pub tools: Vec<Arc<dyn Tool>>,
    pub skipped: Vec<DirectSkip>,
}

impl DirectSurface {
    /// 工具签名（按名字排序，与 `ToolSurface` 的稳定顺序一致）。
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.iter().map(|tool| tool.spec()).collect();
        specs.sort_by(|left, right| left.name.cmp(&right.name));
        specs
    }
}

// ------------------------------------------------------------------ 命名

/// 直接工具在模型工具面上的名字：`<server>__<tool>`。
///
/// 规范化规则（与 dsalpa `direct_tool_name` 同目的：**provider 能接受、且两个不同
/// 的工具不会悄悄共用一个名字**）：
/// - 每段只保留 `[A-Za-z0-9_-]`，其余字符（空格、点、冒号、非 ASCII）替换为 `_`，
///   连续的 `_` 收敛成一个、首尾 `_` 去掉；空段用 `mcp` 占位；
/// - 总长 > 64 时用 `<前缀>__<sha256(server\0tool) 前 16 hex>`：tool 段被截断，
///   但**名字仍然由 (server, tool) 唯一决定**（同一对永远同一个名字，prefix cache 稳定）。
///
/// 折叠判重不在这里做（见 [`resolve_direct_tools`]）：规范化后的重名要**跳过**，
/// 而不是悄悄覆盖。
#[must_use]
pub fn direct_tool_name(server: &str, tool: &str) -> String {
    let base = format!(
        "{}{}{}",
        sanitize_segment(server),
        TOOL_NAME_SEPARATOR,
        sanitize_segment(tool)
    );
    if base.len() <= MAX_TOOL_NAME_LEN {
        return base;
    }
    let digest = short_digest(server, tool);
    format!(
        "{}{}{}",
        &base[..TRUNCATED_PREFIX_KEEP],
        TOOL_NAME_SEPARATOR,
        digest
    )
}

/// 这个名字被截断时，server 段保留的字节数（64 - `__` - 16 hex 摘要）。
const TRUNCATED_PREFIX_KEEP: usize =
    MAX_TOOL_NAME_LEN.saturating_sub(TOOL_NAME_SEPARATOR.len() + SHORT_DIGEST_LEN);

/// 短摘要的长度（`SHORT_DIGEST_BYTES` 个字节写成 hex）。
const SHORT_DIGEST_LEN: usize = SHORT_DIGEST_BYTES * 2;

/// [`short_digest`] 取原始摘要的前 8 个字节。
const SHORT_DIGEST_BYTES: usize = 8;

/// 一段工具名（server 或 tool）的规范化；结果非空且只含 `[A-Za-z0-9_-]`。
///
/// 校验尚未同步的具体工具名时也使用同一规则。
pub(crate) fn sanitize_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_underscore = false;
    for ch in raw.chars() {
        let keep = ch.is_ascii_alphanumeric() || ch == '-';
        if keep {
            if pending_underscore {
                out.push('_');
                pending_underscore = false;
            }
            out.push(ch);
        } else if ch == '_' {
            // 下划线本身合法，但参与"连续下划线收敛"。
            pending_underscore = !out.is_empty();
        } else {
            pending_underscore = !out.is_empty();
        }
    }
    if out.is_empty() {
        "mcp".to_owned()
    } else {
        out
    }
}

/// `(server, tool)` 的稳定短摘要：`sha256(server || 0 || tool)` 的前 16 个 hex。
fn short_digest(server: &str, tool: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.as_bytes());
    hasher.update([0_u8]);
    hasher.update(tool.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(SHORT_DIGEST_LEN);
    for byte in digest.iter().take(SHORT_DIGEST_BYTES) {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// ------------------------------------------------------------------ 装配

/// 一个可以走 direct 的 server 行（工作区级或继承来的用户级 / 内置的浏览器）。
struct DirectServer {
    key: McpServerKey,
    transport: McpTransport,
    url: Option<String>,
    header_refs: Vec<String>,
    /// issue #256：只有 `host` 放置的 remote server 才走控制面 typed call。
    placement: McpPlacement,
    /// server 行上的工具暴露形态（决定工具描述压不压缩）。
    exposure: McpToolExposureMode,
    /// 内置 server（当前只有 `browser`）：工具清单来自
    /// [`crate::browser_snapshot`] 的进程内快照，不是数据库的 `mcp_tool_snapshots`。
    builtin: bool,
}

impl DirectServer {
    fn name(&self) -> &str {
        self.key.name()
    }
}

/// 一个 server 的工具目录 + 凭据。
struct DirectCatalog {
    servers: Vec<DirectServer>,
    /// 这个工作区的凭据身份（vault 是**用户级**的）。
    credential_user: Option<String>,
}

/// 读这个工作区可见的 MCP server（工作区级 + 继承的用户级）。
///
/// 合并规则照抄 T3 overlay（`mcp_overlay.rs`）：**更具体的作用域胜出**，同名的
/// 工作区 server 覆盖用户级 server；只取 `enabled` 的行。凭据身份取**工作区所有者**
/// ——server 集合本身就是按它解析的（继承规则），拿别人的 vault 解引用会对不上。
async fn direct_catalog(
    state: &AppState,
    workspace_id: WorkspaceId,
    bot: Option<&Bot>,
) -> DirectCatalog {
    let workspace = match state.stores.workspace.get(workspace_id).await {
        Ok(workspace) => workspace,
        Err(err) => {
            tracing::warn!(%workspace_id, error = %err, "读工作区失败；direct 工具只用工作区级 server");
            None
        }
    };
    // 凭据与继承范围用**同一个身份**（工作区所有者）：server 集合就是按它解析的，
    // 拿另一个人的 vault 去解引用会对不上。T6 的 run vault 发布用的是回合发起者，
    // 共享工作区里两者可能不同——v1 记录为已知限制（与 T3/T6 已存在的口径一致），
    // 不在这里发明第二套归属规则。
    let owner = workspace
        .as_ref()
        .map(|workspace| workspace.owner_id.clone())
        .or_else(|| bot.map(|bot| bot.user_id.clone()));
    let credential_user = owner.clone();
    let inherited_owner = owner;

    let mut servers = Vec::new();
    let mut workspace_names: HashSet<String> = HashSet::new();
    match state.stores.mcp.list_servers(workspace_id).await {
        Ok(rows) => {
            for row in rows.into_iter().filter(|row| row.enabled) {
                workspace_names.insert(row.name.clone());
                servers.push(DirectServer {
                    key: McpServerKey::workspace(workspace_id, row.name),
                    transport: row.transport,
                    url: row.url,
                    header_refs: row.header_refs,
                    placement: row.placement,
                    exposure: row.tool_exposure_mode,
                    builtin: false,
                });
            }
        }
        Err(err) => {
            tracing::warn!(%workspace_id, error = %err, "读 MCP server 失败；direct 工具面为空");
        }
    }
    if let Some(owner) = inherited_owner.as_deref() {
        match state.stores.mcp_user.list_inherited_servers(owner).await {
            Ok(rows) => {
                for row in rows.into_iter().filter(|row| row.enabled) {
                    if workspace_names.contains(&row.name) {
                        continue;
                    }
                    servers.push(DirectServer {
                        key: McpServerKey::user(owner, row.name),
                        transport: row.transport,
                        url: row.url,
                        header_refs: row.header_refs,
                        placement: row.placement,
                        exposure: row.tool_exposure_mode,
                        builtin: false,
                    });
                }
            }
            Err(err) => {
                tracing::warn!(%owner, error = %err, "读用户级 MCP server 失败；只用工作区级 server");
            }
        }
    }
    // 浏览器内置 MCP server：部署配了端点、且能力开关打开时，接进**这条线程**
    // 的工具面（不是某个用户存的 server 行）。它走同一套 direct 装配与同一个
    // HTTP 出口；工具清单仍来自快照（`tools/list` 的浏览器同步在下一批），所以
    // 本批只登记"去哪儿拨"。
    if let Some(builtin) = crate::browser::browser_mcp_entry_for(state)
        && !servers.iter().any(|server| server.name() == builtin.name)
    {
        servers.push(browser_direct_server(workspace_id, &builtin));
    }
    DirectCatalog {
        servers,
        credential_user,
    }
}

/// `mcp_surface` 的内置项 → direct 面的 server 行。
///
/// 浏览器端点只绑回环、不带凭据，所以 `header_refs` 为空（没有 vault 解引用）。
/// 快照键按**工作区**存：浏览器是"这台机器上的浏览器"，同一部署的不同工作区各
/// 有一台（沙箱按工作区隔离）。
fn browser_direct_server(
    workspace_id: WorkspaceId,
    server: &crate::BuiltinMcpServer,
) -> DirectServer {
    DirectServer {
        key: McpServerKey::workspace(workspace_id, server.name.clone()),
        transport: McpTransport::Http,
        url: server.url.clone(),
        header_refs: Vec::new(),
        // 浏览器端点只绑回环、由部署配置提供，没有"沙箱放置"这回事。
        placement: McpPlacement::Host,
        // 内置项保持原样透传（不是用户行的可配置暴露形态）。
        exposure: McpToolExposureMode::Detailed,
        builtin: true,
    }
}

/// 装配一个工作区的直接工具面。
///
/// 逐 server：`transport` 必须 remote → 读快照 → 用 T1 的 [`split_tools`] 拿
/// `direct` 集合 → 解 vault header（只解这个 server 引用的 key）→ 校验名字 →
/// 构造 [`McpDirectTool`]。任何一步失败都只跳过这个 server/工具并记 [`DirectSkip`]。
pub async fn resolve_direct_tools(
    state: &AppState,
    workspace_id: WorkspaceId,
    bot: Option<&Bot>,
    tools: &TurnTools,
) -> DirectSurface {
    let catalog = direct_catalog(state, workspace_id, bot).await;
    let approval = requires_approval_for_direct(tools);
    let workspace_root = state.workspace_root_for_id(workspace_id).await;
    let mut surface = DirectSurface::default();
    // 全局折叠判重：两个 server 的工具规范化后可能同名，模型面只能有一个。
    let mut seen: BTreeMap<String, String> = BTreeMap::new();

    for server in &catalog.servers {
        let key = server.key.clone();
        // issue #256：placement=sandbox 的 remote server 调用发生在沙箱里，
        // 控制面不拨它。host 侧 probe 只用于发现/缓存，不代表可以在这里调用。
        if server.placement != McpPlacement::Host {
            tracing::debug!(
                server = %server.name(),
                "placement=sandbox：不给这个 server 装配 direct 工具（调用在沙箱）"
            );
            surface.skipped.push(DirectSkip {
                server: server.name().to_owned(),
                tool: None,
                error: McpDirectError::NotHostPlacement {
                    server: server.name().to_owned(),
                },
            });
            continue;
        }
        // 内置 server（浏览器）没有 `mcp_servers` 行，工具清单来自端点同步后的
        // 进程内快照；普通 server 仍然只认库里的 `mcp_tool_snapshots`。
        let snapshot = if server.builtin {
            state
                .browser_snapshots
                .ensure_synced(state, workspace_id)
                .await
        } else {
            match state.stores.mcp_snapshots.snapshot(&key).await {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    let error = McpDirectError::Store(err.to_string());
                    tracing::warn!(
                        server = %server.name(),
                        code = error.code(),
                        error = %err,
                        "读工具快照失败；跳过这个 server 的 direct 工具"
                    );
                    surface.skipped.push(DirectSkip {
                        server: server.name().to_owned(),
                        tool: None,
                        error,
                    });
                    continue;
                }
            }
        };
        let templates = direct_templates(&snapshot.tools);
        if templates.is_empty() {
            // 一个只绑 `ptc` 的 stdio server 不该在日志里报"direct 不可用"：
            // 它本来就没有 direct 工具。先看快照、再看 transport。
            continue;
        }
        let direct_only = templates
            .iter()
            .any(|tool| tool.binding == roostbot_store::ToolBinding::Direct);
        let endpoint =
            match remote_endpoint(state, server, catalog.credential_user.as_deref()).await {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    // stdio 的 direct-only 工具会**完全不可达**（T3 不生成它的 wrapper）；
                    // `both` 只是少了 direct 半边。两种都降级，但日志级别不同——前者要
                    // 让运维看见"这个绑定不会生效"。
                    let is_stdio = matches!(error, McpDirectError::DirectRequiresRemote { .. });
                    if direct_only || !is_stdio {
                        tracing::warn!(
                            server = %server.name(),
                            code = error.code(),
                            status = error.status(),
                            direct_only,
                            error = %error,
                            "direct 工具不可用；跳过这个 server"
                        );
                    } else {
                        tracing::debug!(
                            server = %server.name(),
                            code = error.code(),
                            error = %error,
                            "both 工具的 direct 半边不可用（wrapper 仍在）"
                        );
                    }
                    surface.skipped.push(DirectSkip {
                        server: server.name().to_owned(),
                        tool: None,
                        error,
                    });
                    continue;
                }
            };
        for tool in templates {
            let full_name = direct_tool_name(server.name(), &tool.name);
            // 身份窄化：direct 工具在 `narrow_tools` 之后才并入，所以这里
            // 必须用同一套 allow/deny 判定自己筛一遍。
            if !tools.allows(&full_name) {
                tracing::debug!(
                    tool = %full_name,
                    "direct 工具被身份的工具面 deny 掉"
                );
                continue;
            }
            let folded = fold_tool_name(&full_name);
            if let Some(existing) = seen.get(&folded) {
                let error = McpDirectError::ToolNameConflict(format!(
                    "{existing} 与 {full_name} 折叠后同名"
                ));
                tracing::warn!(
                    server = %server.name(),
                    tool = %tool.name,
                    name = %full_name,
                    code = error.code(),
                    "direct 工具名冲突；跳过后者"
                );
                surface.skipped.push(DirectSkip {
                    server: server.name().to_owned(),
                    tool: Some(full_name),
                    error,
                });
                continue;
            }
            seen.insert(folded, full_name.clone());
            let spec = ToolSpec {
                name: full_name,
                description: description_of(tool, server.exposure),
                parameters: parameters_of(&tool.schema),
            };
            surface.tools.push(Arc::new(McpDirectTool {
                spec,
                server: server.name().to_owned(),
                tool: tool.name.clone(),
                tool_folded: tool.folded_name.clone(),
                endpoint: endpoint.clone(),
                snapshots: Arc::clone(&state.stores.mcp_snapshots),
                key: key.clone(),
                workspace_root: workspace_root.clone(),
                requires_approval: approval,
                binding: tool.binding.as_str(),
                telemetry: state.telemetry.clone(),
            }));
        }
    }
    surface
}

/// 只回签名版本（契约/诊断用）。工具本身由 [`attach_direct_tools`] 注册。
pub async fn direct_tools_for(
    state: &AppState,
    workspace_id: WorkspaceId,
    bot: Option<&Bot>,
    tools: &TurnTools,
) -> Vec<ToolSpec> {
    resolve_direct_tools(state, workspace_id, bot, tools)
        .await
        .specs()
}

/// 在 `narrow_tools` **之后**把 direct 工具并入工具集。
///
/// 顺序（与任务书一致）：基础工具 → 身份窄化 → **direct** → PTC 二次装配。
/// 已经占用这个名字的工具（内置工具/插件工具）不覆盖：`ToolRegistry::register`
/// 是同名覆盖语义，而"后者静默覆盖前者"正是工具面最不该发生的事。
///
/// **预设 MCP**（`assets/mcp/*.json`，如 astock-data）接在最后：它们的地址来自
/// 部署环境变量而不是工作区里的一行，所以不走快照/绑定这条路。未配置地址的预设
/// 零网络、零工具（见 [`crate::mcp_presets`]）。
pub async fn attach_direct_tools(
    state: &AppState,
    workspace_id: WorkspaceId,
    bot: Option<&Bot>,
    tools: &TurnTools,
    registry: ToolRegistry,
    sidecar: Option<&crate::mcp_stdio_bridge::SidecarSandbox>,
) -> ToolRegistry {
    let approval = requires_approval_for_direct(tools);
    let surface = resolve_direct_tools(state, workspace_id, bot, tools).await;
    for tool in surface.tools {
        let name = tool.spec().name;
        if registry.get(&name).is_some() {
            tracing::warn!(
                tool = %name,
                "direct 工具与已有工具同名；跳过（不覆盖）"
            );
            continue;
        }
        registry.register(tool);
    }
    let registry =
        crate::mcp_presets::attach_configured(registry, approval, sidecar, &state.telemetry).await;
    // 预设 / sidecar 工具在 `narrow` **之后**才注册（它们需要沙箱执行面），所以
    // 必须在这里再按同一份权限快照筛一遍：否则角色的 `deny_tools` 与身份的
    // `tools_deny` 对 `a-share__*` 这类动态工具名不生效（issue #309）。
    // 角色的 `tools` 白名单支持尾部 `*` 正是为了让 `a-share__*` 这类名字能通过。
    tools.narrow(registry)
}

/// 快照里绑定进 direct 面的工具（`direct` + `both`），保持快照顺序。
///
/// 用 T1 的 [`split_tools`] 而不是自己按 `binding` 字符串分叉：这是"一个工具只有
/// 一条路"的唯一实现。`folded_name` 直接用库里的列，读路径不重算。
fn direct_templates(tools: &[SnapshotTool]) -> Vec<&SnapshotTool> {
    let split = split_tools(
        tools
            .iter()
            .map(|tool| (tool.folded_name.as_str(), tool.binding)),
    );
    let direct: HashSet<&str> = split.direct.iter().map(String::as_str).collect();
    tools
        .iter()
        .filter(|tool| direct.contains(tool.folded_name.as_str()))
        .collect()
}

/// direct 工具要不要审批：**跟 bot 的 `approval` 档**（审批是独立轴，不是绑定的
/// 一档）。
///
/// `ask` / `edits` → 每次 direct 调用都要问；`auto` / `full` → 不问（策略仍在
/// server 侧生效）。`edits` 下把"所有 direct 工具"都算进写类：MCP 工具是**不透明**
/// 的外部动作，v1 没有 vendor 能力表能区分读写（T1 的 `classify_tool` 在 v1 一律
/// 返回 `Standard`），所以 fail closed——问一次比默默改数据好。
#[must_use]
pub fn requires_approval_for_direct(tools: &TurnTools) -> bool {
    tools.approval_requires_gate()
}

/// 解析 remote endpoint（URL + 解好的 header）。stdio / 缺地址在这里被拒。
async fn remote_endpoint(
    state: &AppState,
    server: &DirectServer,
    credential_user: Option<&str>,
) -> Result<RpcEndpoint, McpDirectError> {
    match server.transport {
        McpTransport::Stdio => Err(McpDirectError::DirectRequiresRemote {
            server: server.name().to_owned(),
        }),
        McpTransport::Http | McpTransport::Sse => {
            let url = server
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| McpDirectError::Unconfigured {
                    server: server.name().to_owned(),
                    reason: "remote server 没有 url".to_owned(),
                })?;
            let headers = resolve_headers(state, server, credential_user).await?;
            Ok(RpcEndpoint {
                url: url.to_owned(),
                headers,
                no_redirect: false,
            })
        }
    }
}

/// 是否是协议保留头（发现/调用都不许配置覆盖）。
pub(crate) fn is_reserved_header(name: &str) -> bool {
    RESERVED_HEADERS
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

/// 只解封**这个 server 引用的 header key**（T6 的 `vault_snapshot` 按名过滤）。
///
/// 库里没有的引用跳过（与 T6 的发布路径一致：运行期缺 header 会得到一个明确的
/// 401/403，而不是装配期把整个工具面拖没）。保留头 / 非法头名 / 含换行的值都跳过，
/// 因为它们会静默改坏 framing 或注入额外 header。
async fn resolve_headers(
    state: &AppState,
    server: &DirectServer,
    credential_user: Option<&str>,
) -> Result<Vec<(String, String)>, McpDirectError> {
    if server.header_refs.is_empty() {
        return Ok(Vec::new());
    }
    let Some(user) = credential_user else {
        return Err(McpDirectError::Vault(format!(
            "server {} 引用了 header，但这个工作区没有凭据身份",
            server.name()
        )));
    };
    let values = crate::vault::resolve_secret_values(state, user, &server.header_refs)
        .await
        .map_err(|err| McpDirectError::Vault(err.to_string()))?;
    let mut headers = Vec::with_capacity(server.header_refs.len());
    for name in &server.header_refs {
        let Some(value) = values.get(name) else {
            tracing::warn!(
                server = %server.name(),
                header = %name,
                "server 引用的 vault secret 不存在；本次调用不带这个 header"
            );
            continue;
        };
        if RESERVED_HEADERS
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(name))
        {
            tracing::warn!(
                server = %server.name(),
                header = %name,
                "header 属于协议保留头，忽略"
            );
            continue;
        }
        if reqwest::header::HeaderValue::from_str(value).is_err()
            || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
        {
            tracing::warn!(
                server = %server.name(),
                header = %name,
                "header 名或值不合法（含换行/非法字符），忽略"
            );
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    Ok(headers)
}

fn description_of(tool: &SnapshotTool, exposure: McpToolExposureMode) -> String {
    let description = tool.description.trim();
    if description.is_empty() {
        let fallback = format!("MCP 工具 {}（由服务端提供）", tool.name);
        return crate::mcp_surface::description_with_read_only(exposure, &fallback, tool.read_only);
    }
    crate::mcp_surface::description_with_read_only(exposure, description, tool.read_only)
}

/// 参数 schema：只接受 JSON 对象；其它形状（null/字符串）包成空对象 schema，
/// 避免把一个非法的 `parameters` 原样塞进 provider 请求。
pub(crate) fn parameters_of(schema: &Value) -> Value {
    match schema {
        Value::Object(_) => schema.clone(),
        _ => json!({"type": "object", "properties": {}}),
    }
}

// ------------------------------------------------------------------ 工具实现

/// 一个直接绑定的 MCP 工具：`call()` = 一次 JSON-RPC `tools/call`。
///
/// 手写 `Debug`：`endpoint.headers` 里有 vault 明文，不能随 `{:?}` 进日志
/// （引擎在超时/并发错误里会打印工具名与错误，不会打印工具定义，但不赌）。
pub struct McpDirectTool {
    spec: ToolSpec,
    server: String,
    /// 服务端认的原始工具名（不发折叠名：折叠只用于比较）。
    tool: String,
    /// 库里的折叠名（调用前复核快照用）。
    tool_folded: String,
    endpoint: RpcEndpoint,
    snapshots: Arc<dyn McpSnapshotStore>,
    key: McpServerKey,
    workspace_root: PathBuf,
    requires_approval: bool,
    /// 工具在快照里的绑定（`direct` / `both`），只用于指标 label。
    binding: &'static str,
    /// `mcp_tool_calls_total{server,binding,ok}` 的出口（默认 disabled）。
    /// **只进指标 label 的三个有限值**：server 名（配置 key）、binding、ok；
    /// 工具名／参数／结果不进 label（与通用 `tool_calls_total{tool,ok}` 是两个
    /// 诊断面，不重复计数）。
    telemetry: roostbot_telemetry::Telemetry,
}

impl std::fmt::Debug for McpDirectTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpDirectTool")
            .field("name", &self.spec.name)
            .field("server", &self.server)
            .field("tool", &self.tool)
            .field("url", &self.endpoint.url)
            .field("headers", &self.endpoint.headers.len())
            .field("requires_approval", &self.requires_approval)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct RpcEndpoint {
    url: String,
    /// header 名 → vault 明文（不 Debug 打印）。
    headers: Vec<(String, String)>,
    /// `true` = 探测客户端**不跟随重定向**（安装期探活的安全边界，防 SSRF）。
    no_redirect: bool,
}

#[async_trait]
impl Tool for McpDirectTool {
    fn mcp_server_name(&self) -> Option<&str> {
        Some(&self.server)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn requires_approval(&self) -> bool {
        self.requires_approval
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let result = self.call_and_report(args).await;
        // 指标口径是"进过这个工具实现、且尝试了远端 call"：参数校验失败 /
        // 快照复核失败也算一次（`ok=false`），与 tool_calls_total 的 ok 口径一致。
        self.telemetry
            .mcp_tool_call(&self.server, self.binding, result.is_ok());
        result
    }
}

impl McpDirectTool {
    /// `Tool::call` 的本体（`ok` 指标在 `call` 里统一打，失败也算一次尝试）。
    async fn call_and_report(&self, args: Value) -> Result<ToolOutput, ToolError> {
        // 快照里的 `inputSchema` 在本地先校验；坏参数不发往远端。
        // 放在 `ensure_still_direct` 之前：参数错是调用方错误，优先于
        // "工具被重新同步掉了"这类装配状态。
        crate::mcp_args::validate_mcp_arguments(&self.spec.name, &self.spec.parameters, &args)?;
        // 调用前复核快照：工具可能在回合中途被重新同步掉、或绑定改回了 ptc。
        // 快照是唯一工具清单来源，所以这里不是"额外保险"，是语义的一部分。
        self.ensure_still_direct().await?;
        self.call_remote(args).await.map_err(ToolError::from)
    }

    /// 复核快照里仍然存在这个工具，且绑定仍然是 direct/both。
    async fn ensure_still_direct(&self) -> Result<(), McpDirectError> {
        let snapshot = self
            .snapshots
            .snapshot(&self.key)
            .await
            .map_err(|err| McpDirectError::Store(err.to_string()))?;
        let current = snapshot.tools.iter().find(|tool| {
            tool.folded_name == self.tool_folded || fold_tool_name(&tool.name) == self.tool_folded
        });
        let Some(current) = current else {
            return Err(McpDirectError::ToolNotFound(format!(
                "{}.{}",
                self.server, self.tool
            )));
        };
        if !current.binding.is_direct() {
            return Err(McpDirectError::ToolNotFound(format!(
                "{}.{}（绑定已改为 {}）",
                self.server, self.tool, current.binding
            )));
        }
        Ok(())
    }

    /// 真正的一次 typed call。返回给模型的文本（大结果已经落盘）+ 图片制品。
    ///
    /// issue #191：Playwright 的 `browser_take_screenshot` 在 `content` 里返回
    /// `{type:"image", data, mimeType}`。这些字节不能变成模型读的 JSON 文本
    /// （base64 既撑爆上下文又读不懂），也不能被 256 KiB 落盘规则吞掉；这里把
    /// 图片提升成 `ToolOutput.artifact`，由 `ImageCapture` 在下一轮按多模态发送。
    async fn call_remote(&self, args: Value) -> Result<ToolOutput, McpDirectError> {
        let mut session = RpcSession::new(&self.endpoint);
        session.initialize().await?;
        let reply = session
            .request(
                "tools/call",
                json!({"name": self.tool, "arguments": args}),
                CALL_TIMEOUT,
            )
            .await?;
        let envelope = result_of(&reply)?;
        let value = unwrap_content(envelope);
        let artifact = image_artifact(&value);
        let rendered = render_for_model(&value);
        let content = if rendered.len() <= RESULT_MAX_BYTES {
            rendered
        } else {
            spill_result(&self.workspace_root, &self.server, &self.tool, &rendered)
        };
        let mut output = ToolOutput::text(content);
        output.artifact = artifact;
        Ok(output)
    }
}

/// 一个 JSON-RPC 会话（一次 typed call 的生命周期）。
///
/// streamable HTTP 的会话状态只有两样：`Mcp-Session-Id` 与协商后的协议版本。
/// 一次调用结束后不再使用；T5 会在 run 内复用 relay 会话（dsalpha 的 `drive`）。
struct RpcSession<'a> {
    endpoint: &'a RpcEndpoint,
    session_id: Option<String>,
    protocol_version: String,
    next_id: u64,
}

impl<'a> RpcSession<'a> {
    fn new(endpoint: &'a RpcEndpoint) -> Self {
        Self {
            endpoint,
            session_id: None,
            protocol_version: MCP_PROTOCOL_VERSION.to_owned(),
            next_id: 1,
        }
    }

    async fn initialize(&mut self) -> Result<(), McpDirectError> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": self.take_id(),
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "roostbot-mcp-direct", "version": "1.0.0"},
            },
        });
        let reply = self.request_message(&message, STARTUP_TIMEOUT).await?;
        let result = result_of(&reply)?;
        if let Some(version) = result.get("protocolVersion").and_then(Value::as_str) {
            version.clone_into(&mut self.protocol_version);
        }
        // 通知不要求回复；服务器回 202/空体都正常，失败也不阻断首次调用。
        let _ = self
            .notify("notifications/initialized", json!({}), NOTIFY_TIMEOUT)
            .await;
        Ok(())
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpDirectError> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": self.take_id(),
            "method": method,
            "params": params,
        });
        self.request_message(&message, timeout).await
    }

    async fn request_message(
        &mut self,
        message: &Value,
        timeout: Duration,
    ) -> Result<Value, McpDirectError> {
        let request_id = message.get("id").and_then(Value::as_u64).unwrap_or(0);
        let (headers, body) = post_jsonrpc(
            self.endpoint,
            self.session_id.as_deref(),
            &self.protocol_version,
            message,
            timeout,
        )
        .await?;
        if let Some(session) = headers
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            self.session_id = Some(session.to_owned());
        }
        if body.is_empty() {
            return Err(McpDirectError::Transport("服务端返回空回复".to_owned()));
        }
        let payload: Value = serde_json::from_slice(&body)
            .map_err(|err| McpDirectError::Transport(format!("回复不是合法 JSON: {err}")))?;
        let reply = select_reply(payload, request_id).ok_or_else(|| {
            McpDirectError::ServerError(format!("回复里没有 id={request_id} 的消息"))
        })?;
        Ok(reply)
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpDirectError> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let (headers, _) = post_jsonrpc(
            self.endpoint,
            self.session_id.as_deref(),
            &self.protocol_version,
            &message,
            timeout,
        )
        .await?;
        if let Some(session) = headers
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            self.session_id = Some(session.to_owned());
        }
        Ok(())
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

/// 一次 JSON-RPC POST（唯一 HTTP 出口）。
///
/// 请求头：`Content-Type` / `Accept`（JSON 与 SSE 都接受）/ `MCP-Protocol-Version` /
/// `Mcp-Session-Id` / 该 server 的 vault header。回复体按 `text/event-stream` 与否
/// 分别解析；读取有 16 MiB 上限。
async fn post_jsonrpc(
    endpoint: &RpcEndpoint,
    session_id: Option<&str>,
    protocol_version: &str,
    message: &Value,
    timeout: Duration,
) -> Result<(reqwest::header::HeaderMap, Vec<u8>), McpDirectError> {
    let client = if endpoint.no_redirect {
        http_client_no_redirect()
    } else {
        http_client()
    };
    let mut request = client
        .post(&endpoint.url)
        .timeout(timeout)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header("MCP-Protocol-Version", protocol_version)
        .json(message);
    if let Some(session) = session_id {
        request = request.header("Mcp-Session-Id", session);
    }
    for (name, value) in &endpoint.headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|err| McpDirectError::Transport(format!("header 名非法: {err}")))?;
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| McpDirectError::Transport("header 值非法".to_owned()))?;
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|err| {
        if err.is_timeout() {
            McpDirectError::Transport(format!("请求超时: {err}"))
        } else {
            McpDirectError::Transport(err.to_string())
        }
    })?;
    let status = response.status();
    let headers = response.headers().clone();
    if !status.is_success() {
        let body = read_capped(response).await.unwrap_or_default();
        let detail = String::from_utf8_lossy(&body);
        let detail: String = detail.chars().take(500).collect();
        return Err(match status.as_u16() {
            404 => McpDirectError::ToolNotFound(format!("服务端 404: {detail}")),
            code if (500..600).contains(&code) => {
                McpDirectError::ServerError(format!("HTTP {code}: {detail}"))
            }
            code => McpDirectError::Transport(format!("HTTP {code}: {detail}")),
        });
    }
    let is_sse = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        let request_id = message.get("id").and_then(Value::as_u64);
        let body = read_sse(response, request_id).await?;
        return Ok((headers, body));
    }
    let body = read_capped(response).await?;
    Ok((headers, body))
}

/// 一次不带凭据的 `initialize` → `tools/call` 往返（预设 MCP 用）。
///
/// 与 [`McpDirectTool::call_remote`] 走**同一条** HTTP 出口（[`post_jsonrpc`]）与同
/// 一套解包（[`result_of`] / [`unwrap_content`] / [`render`]）——预设是"没有入库
/// 快照"的 MCP server，不是第二种 MCP 客户端。区别只有两处：地址来自预设文件而
/// 不是工作区里的一行；没有 vault header（预设是公开/内网数据源）。
///
/// 大结果**不落盘**（没有工作区上下文）；调用方自己按 [`RESULT_MAX_BYTES`] 截断。
pub(crate) async fn remote_tool_call(
    url: &str,
    tool: &str,
    args: Value,
) -> Result<String, McpDirectError> {
    let endpoint = RpcEndpoint {
        url: url.to_owned(),
        headers: Vec::new(),
        no_redirect: false,
    };
    let mut session = RpcSession::new(&endpoint);
    session.initialize().await?;
    let reply = session
        .request(
            "tools/call",
            json!({"name": tool, "arguments": args}),
            CALL_TIMEOUT,
        )
        .await?;
    let envelope = result_of(&reply)?;
    let value = unwrap_content(envelope);
    Ok(render(&value))
}

/// 进程级 HTTP 客户端（连接池复用；`Streamable HTTP` 每次调用两次 POST）。
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 探测专用客户端：**不跟随重定向**。
///
/// 安装期探活只允许回环目标；如果跟随 302，回环上的服务就能把探测请求跳到任意
/// 目标（SSRF）。这里直接禁用跳转，宁可在 `301`/`302` 上判失败。
fn http_client_no_redirect() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 读回复体，超过 [`REPLY_MAX_BYTES`] 就拒绝（不把控制面 OOM 掉）。
pub(crate) async fn read_capped(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, McpDirectError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| McpDirectError::Transport(err.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > REPLY_MAX_BYTES {
            return Err(McpDirectError::Transport(format!(
                "回复超过 {REPLY_MAX_BYTES} 字节上限"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 读 SSE 直到拿到 `id == request_id` 的回复（`data:` 可跨多行）。
///
/// 只看 `data:` 行；`event:` / `id:` / `retry:` / 注释行忽略。流可能在服务端保持
/// 打开，所以找到回复就返回，不读到最后。
async fn read_sse(
    mut response: reqwest::Response,
    request_id: Option<u64>,
) -> Result<Vec<u8>, McpDirectError> {
    let mut pending: Vec<u8> = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut consumed = 0_usize;
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|err| McpDirectError::Transport(err.to_string()))?;
        let Some(chunk) = chunk else {
            return Err(McpDirectError::Transport("SSE 在回复前关闭".to_owned()));
        };
        consumed = consumed.saturating_add(chunk.len());
        if consumed > REPLY_MAX_BYTES {
            return Err(McpDirectError::Transport(format!(
                "SSE 回复超过 {REPLY_MAX_BYTES} 字节上限"
            )));
        }
        pending.extend_from_slice(&chunk);
        while let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
            let line_bytes: Vec<u8> = pending.drain(..=position).collect();
            let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len().saturating_sub(1)])
                .trim_end_matches('\r')
                .to_owned();
            if let Some(data) = line.strip_prefix("data:") {
                data_lines.push(data.trim_start().to_owned());
                continue;
            }
            if !line.is_empty() || data_lines.is_empty() {
                continue;
            }
            let blob = data_lines.join("\n");
            data_lines.clear();
            let Ok(message) = serde_json::from_str::<Value>(&blob) else {
                continue;
            };
            if request_id.is_none() || message.get("id").and_then(Value::as_u64) == request_id {
                return Ok(blob.into_bytes());
            }
        }
    }
}

/// JSON-RPC 回复可能是单条对象，也可能是批量数组（取匹配 id 的那条）。
fn select_reply(payload: Value, request_id: u64) -> Option<Value> {
    match payload {
        Value::Array(items) => items
            .into_iter()
            .find(|item| item.get("id").and_then(Value::as_u64) == Some(request_id)),
        Value::Object(_) => Some(payload),
        _ => None,
    }
}

/// 回复里取 `result`；`error` 翻成稳定 [`McpDirectError::ServerError`]。
fn result_of(reply: &Value) -> Result<Value, McpDirectError> {
    if let Some(error) = reply.get("error") {
        let code = error
            .get("code")
            .map(ToString::to_string)
            .unwrap_or_default();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(McpDirectError::ServerError(format!(
            "JSON-RPC error {code}: {message}"
        )));
    }
    reply
        .get("result")
        .cloned()
        .ok_or_else(|| McpDirectError::ServerError("回复里没有 result 字段".to_owned()))
}

/// 与沙箱客户端相同的解包优先级：`structuredContent` → 单个 `text` 块 → 原样。
///
/// `isError: true` 的结果**原样返回给模型**（它是服务端可读的错误正文，不是传输
/// 失败；与 dsalpha 的 `_finalize_result` 同口径）。
fn unwrap_content(envelope: Value) -> Value {
    let Value::Object(map) = &envelope else {
        return envelope;
    };
    if let Some(structured) = map.get("structuredContent") {
        if let Value::Object(inner) = structured
            && inner.len() == 1
            && inner.contains_key("result")
        {
            return inner.get("result").cloned().unwrap_or(Value::Null);
        }
        return structured.clone();
    }
    if let Some(Value::Array(content)) = map.get("content")
        && content.len() == 1
        && let Some(text) = content[0].get("text").and_then(Value::as_str)
    {
        if (text.starts_with('{') || text.starts_with('['))
            && let Ok(parsed) = serde_json::from_str(text)
        {
            return parsed;
        }
        return Value::String(text.to_owned());
    }
    envelope
}

/// 结构化结果 → 模型读的文本：字符串原样，其它用紧凑 JSON。
fn render(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

/// MCP `content` 里的图片块 → `ImageCapture` 认得的制品。
///
/// 形状：`{"images":[{"type":"image","media_type":…,"data":"data:…;base64,…"}]}`。
/// 没有图片块返回 `None`（绝大多数工具结果，行为逐字节不变）。
fn image_artifact(value: &Value) -> Option<Value> {
    let blocks = value.get("content").and_then(Value::as_array)?;
    let mut images = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(data) = block.get("data").and_then(Value::as_str) else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        let media_type = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        images.push(json!({
            "type": "image",
            "media_type": media_type,
            "data": format!("data:{media_type};base64,{data}"),
        }));
    }
    (!images.is_empty()).then(|| json!({ "images": images }))
}

/// 给模型读的文本：图片块换成一句占位（base64 不进上下文），其余原样渲染。
fn render_for_model(value: &Value) -> String {
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
        });
    let Some(blocks) = blocks else {
        return render(value);
    };

    let mut lines = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    lines.push(text.to_owned());
                }
            }
            Some("image") => {
                let media_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image");
                let bytes = block
                    .get("data")
                    .and_then(Value::as_str)
                    .map_or(0, |data| data.trim_end_matches('=').len() * 3 / 4);
                lines.push(format!("[图片：{media_type}，{bytes} 字节]"));
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        "[工具返回了图片，已作为多模态内容附在下一轮上下文]".to_owned()
    } else {
        lines.join("\n")
    }
}

/// 大结果落盘：目录 `0700`、文件 `0600`，回相对路径（`read_file` 可读）。
///
/// 落盘失败不把工具调用变成失败：回"截断 + 字节数 + 没有路径"，至少让模型知道
/// 结果有多大（与 PTC 的 `bound_rpc_result` 同口径）。
fn spill_result(workspace_root: &Path, server: &str, tool: &str, rendered: &str) -> String {
    let bytes = rendered.len();
    let fallback = json!({
        "truncated": true,
        "path": Value::Null,
        "bytes": bytes,
        "note": "结果超过 256 KiB，且本次调用没有可写的结果目录；只回字节数。",
    });
    let dir = workspace_root.join(MCP_RESULTS_RELPATH);
    let written = write_result_file(&dir, server, tool, rendered);
    match written {
        Ok(name) => json!({
            "truncated": true,
            "path": format!("{MCP_RESULTS_RELPATH}/{name}"),
            "bytes": bytes,
            "note": "结果超过 256 KiB，已落到工作区；用 read_file 分段读。",
        })
        .to_string(),
        Err(err) => {
            tracing::warn!(error = %err, "MCP 大结果落盘失败，改为只回摘要");
            fallback.to_string()
        }
    }
}

fn write_result_file(
    dir: &Path,
    server: &str,
    tool: &str,
    rendered: &str,
) -> std::io::Result<String> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let name = format!(
        "mcp-{}-{}-{}.json",
        sanitize_segment(server).to_ascii_lowercase(),
        sanitize_segment(tool).to_ascii_lowercase(),
        uuid::Uuid::now_v7().simple()
    );
    let path = dir.join(&name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(rendered.as_bytes())?;
    file.flush()?;
    Ok(name)
}

// ------------------------------------------------------ 端点直连（浏览器运行时）

/// 直接对一个 streamable HTTP MCP 端点发一次 `tools/call`，返回**原始 `result` 信封**。
///
/// 浏览器运行时（`crate::browser`）用：它手里没有 server 行 / 工具快照，只有
/// `ROOSTBOT_BROWSER_MCP_URL` 这一个端点。这里复用本模块**唯一**的 HTTP 出口
/// （[`RpcSession`]：`initialize` + `notifications/initialized` + 一次调用），所以
/// 会话头、SSE 解析、错误分类与 direct 工具面完全一致。**不**做快照复核——那是
/// direct 工具面的语义，端点直连没有快照。
pub async fn call_http_tool_raw(
    url: &str,
    tool: &str,
    arguments: Value,
    timeout: Duration,
) -> Result<Value, McpDirectError> {
    let endpoint = RpcEndpoint {
        url: url.to_owned(),
        headers: Vec::new(),
        no_redirect: false,
    };
    let mut session = RpcSession::new(&endpoint);
    session.initialize().await?;
    let reply = session
        .request(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            timeout,
        )
        .await?;
    result_of(&reply)
}

/// 端点是否在应答：`initialize` 成功 = MCP 进程活着。
///
/// 这是"浏览器在跑"最便宜的证据（不起 Chrome、不发页面命令）。`timeout` 只包住
/// 握手：调用方通常给 3 秒，比 [`STARTUP_TIMEOUT`] 短得多。
pub async fn probe_http_endpoint(
    url: &str,
    headers: Vec<(String, String)>,
    timeout: Duration,
) -> Result<(), McpDirectError> {
    let endpoint = RpcEndpoint {
        url: url.to_owned(),
        headers,
        no_redirect: true,
    };
    let mut session = RpcSession::new(&endpoint);
    tokio::time::timeout(timeout, session.initialize())
        .await
        .map_err(|_| McpDirectError::Transport("initialize 超时".to_owned()))??;
    Ok(())
}

// ------------------------------------------------------------------ 测试

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::Router;
    use axum::extract::State as AxumState;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use roostbot_agent::approval::{
        ApprovalBroker, ApprovalDecision, ApprovalError, ApprovalRequest,
    };
    use roostbot_agent::builtin::ApprovalGate;
    use roostbot_agent::event::AgentScope;
    use roostbot_agent::message::ToolCall;
    use roostbot_agent::middleware::TurnCtx;
    use roostbot_agent::{AgentEvent, Flow, MemorySink, Middleware};
    use roostbot_core::{Env, RunId, Settings, ThreadId, WorkspaceId};
    use roostbot_mcp_overlay::layout::OverlayLayout;
    use roostbot_policy::ExecPolicy;
    use roostbot_ports::ExecServer;
    use roostbot_sandbox::local::LocalExecServer;
    use roostbot_store::{
        BindingSettings, Bot, BotStatus, McpServerDraft, ROLE_ANALYST, SnapshotToolDraft,
        ToolBinding, UserMcpServerDraft,
    };
    use serde_json::json;
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::secrets::V2SecretBox;

    use super::*;

    const TS: &str = "2026-11-27T00:00:00.000Z";

    // ---------------------------------------------------------- 假 MCP server

    #[derive(Clone)]
    struct FakeMcp {
        seen: Arc<Mutex<FakeSeen>>,
        reply: Arc<dyn Fn(&Value) -> Value + Send + Sync>,
    }

    #[derive(Default)]
    struct FakeSeen {
        methods: Vec<String>,
        headers: Vec<HeaderMap>,
        calls: Vec<Value>,
    }

    async fn fake_mcp(
        AxumState(fake): AxumState<FakeMcp>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let method = body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        {
            let mut seen = fake.seen.lock().expect("假 server 锁未被毒化");
            seen.methods.push(method.clone());
            seen.headers.push(headers.clone());
            if method == "tools/call"
                && let Some(params) = body.get("params")
            {
                seen.calls.push(params.clone());
            }
        }
        match method.as_str() {
            "initialize" => {
                let mut response = Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {},
                        "serverInfo": {"name": "fake", "version": "1.0.0"},
                    },
                }))
                .into_response();
                response
                    .headers_mut()
                    .insert("mcp-session-id", HeaderValue::from_static("fake-session"));
                response
            }
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/call" => {
                // 只接受初始化时发给它的会话：证明 `Mcp-Session-Id` 真的带着走。
                if headers
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok())
                    != Some("fake-session")
                {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                let result = (fake.reply)(&body);
                Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn start_fake(
        reply: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> (String, FakeMcp, tokio::task::JoinHandle<()>) {
        let fake = FakeMcp {
            seen: Arc::new(Mutex::new(FakeSeen::default())),
            reply: Arc::new(reply),
        };
        let app = Router::new()
            .route("/mcp", post(fake_mcp))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定假 server");
        let addr = listener.local_addr().expect("本地地址");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("假 server 运行");
        });
        (format!("http://{addr}/mcp"), fake, handle)
    }

    // ---------------------------------------------------------------- fixture

    fn test_settings(data_dir: PathBuf) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir,
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn test_state(data_dir: PathBuf) -> AppState {
        AppState::builder(test_settings(data_dir), None)
            .without_sandbox()
            .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
            .build()
    }

    async fn home(state: &AppState, owner: &str) -> WorkspaceId {
        let workspace = crate::conversation::home_workspace(state, owner);
        let id = workspace.id;
        state
            .stores
            .workspace
            .ensure_home(workspace)
            .await
            .expect("建 home 工作区");
        id
    }

    fn server_draft(name: &str, transport: McpTransport, url: Option<&str>) -> McpServerDraft {
        McpServerDraft {
            name: name.to_owned(),
            transport,
            command: (transport == McpTransport::Stdio).then(|| "python3".to_owned()),
            args: Vec::new(),
            env_refs: Vec::new(),
            url: url.map(str::to_owned),
            header_refs: Vec::new(),
            enabled: true,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            placement: if transport == McpTransport::Stdio {
                roostbot_store::McpPlacement::Sandbox
            } else {
                roostbot_store::McpPlacement::Host
            },
            discovery_uses_secrets: false,
            source_plugin: None,
        }
    }

    async fn add_server(
        state: &AppState,
        workspace_id: WorkspaceId,
        draft: McpServerDraft,
    ) -> McpServerKey {
        let name = draft.name.clone();
        state
            .stores
            .mcp
            .create_server(workspace_id, draft)
            .await
            .expect("建 server 行");
        McpServerKey::workspace(workspace_id, name)
    }

    /// 写快照 + 绑定 override（先写设置，快照的 `binding` 列才按新设置物化）。
    async fn set_tools(
        state: &AppState,
        key: &McpServerKey,
        overrides: &[(&str, ToolBinding)],
        tools: &[(&str, &str)],
    ) {
        let schemas: Vec<(&str, &str, Value)> = tools
            .iter()
            .map(|(name, description)| {
                (
                    *name,
                    *description,
                    json!({
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                    }),
                )
            })
            .collect();
        set_tools_with_schemas(state, key, overrides, &schemas).await;
    }

    /// 同 [`set_tools`]，但每个工具带自己的 `inputSchema`（本地参数校验用例）。
    async fn set_tools_with_schemas(
        state: &AppState,
        key: &McpServerKey,
        overrides: &[(&str, ToolBinding)],
        tools: &[(&str, &str, Value)],
    ) {
        let mut settings = BindingSettings::new();
        for (name, binding) in overrides {
            settings.set_override(name, *binding);
        }
        state
            .stores
            .mcp_snapshots
            .set_binding_settings(key, settings)
            .await
            .expect("写绑定设置");
        state
            .stores
            .mcp_snapshots
            .replace_snapshot(
                key,
                tools
                    .iter()
                    .map(|(name, description, schema)| {
                        SnapshotToolDraft::new(*name, *description, schema.clone())
                    })
                    .collect(),
                TS,
            )
            .await
            .expect("写快照");
    }

    fn bot_with(approval: roostbot_store::ApprovalMode) -> Bot {
        Bot {
            id: Uuid::now_v7(),
            user_id: "alice".to_owned(),
            workspace_id: None,
            name: "bot".to_owned(),
            role: ROLE_ANALYST.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval,
            memory_scopes: Vec::new(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: "alice".to_owned(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn tool_ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    fn tool_named(surface: &DirectSurface, name: &str) -> Arc<dyn Tool> {
        surface
            .tools
            .iter()
            .find(|tool| tool.spec().name == name)
            .unwrap_or_else(|| panic!("直接工具面里没有 {name}"))
            .clone()
    }

    // ------------------------------------------------------------------ 用例

    #[tokio::test]
    async fn workspace_allowlists_use_the_full_server_name_even_when_prefixes_collide() {
        use roostbot_protocol::tool_surface::WorkspaceToolSettings;

        let dir = TempDir::new().expect("temporary directory");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        // Truncation leaves an underscore at byte 46; the first "__" in the
        // resulting tool name actually starts one byte earlier.
        let prefix = format!("{}_", "s".repeat(45));
        let allowed = format!("{prefix}allowed-server");
        let other = format!("{prefix}another-server");
        for server in [&allowed, &other] {
            let key = add_server(
                &state,
                workspace_id,
                server_draft(server, McpTransport::Http, Some("http://127.0.0.1:9/mcp")),
            )
            .await;
            set_tools(
                &state,
                &key,
                &[("echo", ToolBinding::Direct)],
                &[("echo", "echo")],
            )
            .await;
        }
        let allowed_tool = direct_tool_name(&allowed, "echo");
        let other_tool = direct_tool_name(&other, "echo");
        assert!(allowed_tool.starts_with(&format!("{prefix}__")));
        assert!(other_tool.starts_with(&format!("{prefix}__")));
        assert_ne!(allowed_tool, other_tool);

        for mut settings in [
            WorkspaceToolSettings {
                enabled_mcp_servers: vec![allowed.clone()],
                ..WorkspaceToolSettings::default()
            },
            WorkspaceToolSettings {
                enabled_tools: vec![allowed.clone()],
                ..WorkspaceToolSettings::default()
            },
        ] {
            let known = crate::tool_surface::known_surface(&state, workspace_id, "alice")
                .await
                .expect("read catalog");
            crate::tool_surface::validate(&mut settings, &known).expect("full name is valid");
            let registry = ToolRegistry::new();
            let surface =
                resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
            for tool in surface.tools {
                registry.register(tool);
            }
            assert_eq!(registry.len(), 2);
            let filtered = crate::tool_surface::apply(registry, &settings);
            assert!(filtered.get(&allowed_tool).is_some());
            assert!(filtered.get(&other_tool).is_none());
        }
    }

    /// 1) `direct` 进工具面、`ptc` 不进、`both` 进；签名接口与装配结果一致。
    #[tokio::test]
    async fn direct_enters_surface_ptc_does_not_and_both_does() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("gh", McpTransport::Http, Some("http://127.0.0.1:9/mcp")),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[
                ("read_file", ToolBinding::Ptc),
                ("create_issue", ToolBinding::Direct),
                ("both_tool", ToolBinding::Both),
            ],
            &[
                ("read_file", "读文件"),
                ("create_issue", "建 issue"),
                ("both_tool", "两条路都走"),
            ],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let names: Vec<String> = surface.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(names, vec!["gh__both_tool", "gh__create_issue"]);
        assert!(
            !surface
                .tools
                .iter()
                .any(|tool| tool.spec().name == "gh__read_file"),
            "ptc 工具不得出现在直接工具面"
        );

        // `direct_tools_for` 是同一份答案的签名版本。
        let specs = direct_tools_for(&state, workspace_id, None, &TurnTools::default()).await;
        assert_eq!(specs.len(), 2);

        // 装配进 registry 后，工具面的签名与执行体来自同一次抓取。
        let registry = attach_direct_tools(
            &state,
            workspace_id,
            None,
            &TurnTools::default(),
            ToolRegistry::new(),
            None,
        )
        .await;
        let advertised = registry.surface();
        assert_eq!(
            advertised
                .specs()
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            vec!["gh__both_tool", "gh__create_issue"]
        );
    }

    /// 2) 身份窄化：direct 工具在 `narrow_tools` 之后并入，但 deny/allow 仍然生效。
    #[tokio::test]
    async fn identity_narrowing_applies_to_direct_tools() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("gh", McpTransport::Http, Some("http://127.0.0.1:9/mcp")),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[
                ("create_issue", ToolBinding::Direct),
                ("list_issues", ToolBinding::Direct),
            ],
            &[("create_issue", "建 issue"), ("list_issues", "列 issue")],
        )
        .await;

        let mut deny = bot_with(roostbot_store::ApprovalMode::Auto);
        deny.tools_deny = vec!["gh__create_issue".to_owned()];
        let surface = resolve_direct_tools(
            &state,
            workspace_id,
            Some(&deny),
            &TurnTools::from_bot(Some(&deny), false),
        )
        .await;
        assert_eq!(surface.specs().len(), 1);
        assert_eq!(surface.specs()[0].name, "gh__list_issues");

        let mut allow = bot_with(roostbot_store::ApprovalMode::Auto);
        allow.tools_allow = vec!["gh__create_issue".to_owned()];
        let surface = resolve_direct_tools(
            &state,
            workspace_id,
            Some(&allow),
            &TurnTools::from_bot(Some(&allow), false),
        )
        .await;
        assert_eq!(surface.specs().len(), 1);
        assert_eq!(surface.specs()[0].name, "gh__create_issue");
    }

    /// 3) 折叠后重名只注册一个：`a.b` 与 `a_b` 都规范化成 `a_b__x`。
    #[tokio::test]
    async fn folded_collision_registers_once() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        for server in ["a.b", "a_b"] {
            let key = add_server(
                &state,
                workspace_id,
                server_draft(server, McpTransport::Http, Some("http://127.0.0.1:9/mcp")),
            )
            .await;
            set_tools(
                &state,
                &key,
                &[("x", ToolBinding::Direct)],
                &[("x", "工具 x")],
            )
            .await;
        }

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        assert_eq!(surface.specs().len(), 1, "折叠后同名只能注册一个");
        assert_eq!(surface.specs()[0].name, "a_b__x");
        assert!(
            surface
                .skipped
                .iter()
                .any(|skip| skip.code() == "tool_name_conflict"),
            "被跳过的后者要留下稳定 code"
        );
    }

    /// 4) 名字规范化：非法字符 → `_`；超长 → digest 兜底且仍然只由 (server, tool) 决定。
    #[test]
    fn tool_names_are_normalized_and_capped() {
        assert_eq!(
            direct_tool_name("My Server!", "do.thing"),
            "My_Server__do_thing"
        );
        assert_eq!(direct_tool_name("!!", "??"), "mcp__mcp");

        let server = "s".repeat(80);
        let tool = "t".repeat(80);
        let long = direct_tool_name(&server, &tool);
        assert!(long.len() <= MAX_TOOL_NAME_LEN, "{long}");
        assert!(
            long.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'),
            "{long}"
        );
        // 同一对永远同一个名字（前缀缓存 + 审批规则都要稳定）。
        assert_eq!(long, direct_tool_name(&server, &tool));
        assert_ne!(long, direct_tool_name(&server, &format!("{tool}!")));
    }

    /// 5) 假 HTTP MCP server 往返：initialize → tools/call，会话头带着走。
    #[tokio::test]
    async fn remote_call_round_trips() {
        let (url, fake, _handle) = start_fake(|body| {
            let params = body.get("params").cloned().unwrap_or(Value::Null);
            json!({
                "structuredContent": {"result": {"echo": params.get("arguments").cloned()}},
            })
        })
        .await;
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, Some(&url)),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("echo", ToolBinding::Direct)],
            &[("echo", "回显")],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let tool = tool_named(&surface, "demo__echo");
        let output = tool
            .call(&tool_ctx(), json!({"text": "hi"}))
            .await
            .expect("直接调用成功");
        assert!(output.content.contains("hi"), "{}", output.content);

        let seen = fake.seen.lock().expect("假 server 锁未被毒化");
        assert!(seen.methods.iter().any(|method| method == "initialize"));
        assert!(seen.methods.iter().any(|method| method == "tools/call"));
        assert_eq!(
            seen.calls[0].get("name").and_then(Value::as_str),
            Some("echo")
        );
        assert_eq!(
            seen.calls[0]
                .get("arguments")
                .and_then(|args| args.get("text"))
                .and_then(Value::as_str),
            Some("hi")
        );
    }

    /// 5b) 坏参数在本地被拒（`invalid_tool_arguments` + JSON Pointer），
    /// 不发 `tools/call`；合法参数照常发。快照的 `inputSchema` 是唯一依据。
    #[tokio::test]
    async fn bad_arguments_are_rejected_before_the_remote_call() {
        let (url, fake, _handle) =
            start_fake(|_body| json!({"structuredContent": {"result": "ok"}})).await;
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, Some(&url)),
        )
        .await;
        set_tools_with_schemas(
            &state,
            &key,
            &[("create_issue", ToolBinding::Direct)],
            &[(
                "create_issue",
                "建 issue",
                json!({
                    "type": "object",
                    "properties": {
                        "title": {"type": "string", "minLength": 3},
                        "priority": {"type": "integer", "minimum": 1, "maximum": 5},
                    },
                    "required": ["title"],
                    "additionalProperties": false,
                }),
            )],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let tool = tool_named(&surface, "demo__create_issue");

        // required：根级违约（JSON Pointer = ""）
        let error = tool
            .call(&tool_ctx(), json!({}))
            .await
            .expect_err("缺 title 必须拒绝");
        match error {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("required"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        // minLength：路径精确到 /title
        let error = tool
            .call(&tool_ctx(), json!({"title": "ab"}))
            .await
            .expect_err("title 太短");
        match error {
            ToolError::Coded { message, .. } => {
                assert!(message.contains("/title"), "{message}");
                assert!(message.contains("minLength"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        // maximum：路径精确到 /priority
        let error = tool
            .call(&tool_ctx(), json!({"title": "hello", "priority": 9}))
            .await
            .expect_err("priority 越界");
        match error {
            ToolError::Coded { message, .. } => {
                assert!(message.contains("/priority"), "{message}");
                assert!(message.contains("maximum"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        {
            let seen = fake.seen.lock().expect("假 server 锁未被毒化");
            assert!(
                !seen.methods.iter().any(|method| method == "tools/call"),
                "本地拒绝后不该发 tools/call: {:?}",
                seen.methods
            );
            assert!(seen.calls.is_empty());
        }

        // 合法参数照常发；证明严格校验没有误伤。
        tool.call(&tool_ctx(), json!({"title": "hello", "priority": 3}))
            .await
            .expect("合法参数必须通过");
        let seen = fake.seen.lock().expect("假 server 锁未被毒化");
        assert_eq!(seen.calls.len(), 1);
        assert_eq!(
            seen.calls[0].get("name").and_then(Value::as_str),
            Some("create_issue")
        );
    }

    /// 6) 工具不在快照里（回合中途被重新同步掉）→ `tool_not_found`，不打网络。
    #[tokio::test]
    async fn tool_missing_from_snapshot_returns_tool_not_found() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, Some("http://127.0.0.1:1/mcp")),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("echo", ToolBinding::Direct)],
            &[("echo", "回显")],
        )
        .await;
        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let tool = tool_named(&surface, "demo__echo");

        // 快照整批换掉：echo 没了。
        set_tools(
            &state,
            &key,
            &[("other", ToolBinding::Direct)],
            &[("other", "别的工具")],
        )
        .await;

        let error = tool
            .call(&tool_ctx(), json!({}))
            .await
            .expect_err("工具已不在快照里");
        match error {
            ToolError::Coded { code, .. } => assert_eq!(code, "tool_not_found"),
            other => panic!("应是 tool_not_found，得到 {other:?}"),
        }
    }

    /// 7) 审批：`ask` / `edits` 产生审批 item，`auto` / `full` 不产生。
    #[tokio::test]
    async fn approval_modes_gate_direct_calls() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("gh", McpTransport::Http, Some("http://127.0.0.1:9/mcp")),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("create_issue", ToolBinding::Direct)],
            &[("create_issue", "建 issue")],
        )
        .await;

        for (mode, expected) in [
            (roostbot_store::ApprovalMode::Ask, true),
            (roostbot_store::ApprovalMode::Edits, true),
            (roostbot_store::ApprovalMode::Auto, false),
            (roostbot_store::ApprovalMode::Full, false),
        ] {
            let bot = bot_with(mode);
            let surface = resolve_direct_tools(
                &state,
                workspace_id,
                Some(&bot),
                &TurnTools::from_bot(Some(&bot), false),
            )
            .await;
            let registry = ToolRegistry::new();
            for tool in surface.tools {
                registry.register(tool);
            }
            let advertised = registry.surface();
            assert_eq!(
                advertised.requires_approval("gh__create_issue"),
                expected,
                "approval={mode:?}"
            );

            let broker = Arc::new(RecordingBroker::default());
            let gate = ApprovalGate::new(broker.clone(), Vec::<String>::new());
            let sink = MemorySink::default();
            let mut ctx = TurnCtx::new(
                AgentScope::root(ThreadId::now(), RunId::now()),
                Vec::new(),
                &sink,
            );
            let call = ToolCall {
                id: "call-1".to_owned(),
                name: "gh__create_issue".to_owned(),
                args: json!({"text": "x"}),
            };
            let flow = gate.before_tool(&mut ctx, &call, &advertised).await;
            // 需要审批时返回**终态中断**（回合结束、等作答后续跑）；不需要时照常继续。
            if expected {
                assert!(
                    matches!(flow, Flow::Interrupt { ref reason, .. } if reason == "tool_approval"),
                    "应中断待作答（approval={mode:?}），得到 {flow:?}"
                );
            } else {
                assert!(
                    matches!(flow, Flow::Continue),
                    "不该拦（approval={mode:?}），得到 {flow:?}"
                );
            }
            assert_eq!(
                broker.asked.load(Ordering::SeqCst),
                usize::from(expected),
                "approval={mode:?} 的审批次数"
            );
            let asked_events = sink
                .events()
                .iter()
                .filter(|event| matches!(event, AgentEvent::ApprovalRequested { .. }))
                .count();
            assert_eq!(
                asked_events,
                usize::from(expected),
                "approval={mode:?} 的审批 item"
            );
        }
    }

    /// 8) 绑成 direct 的 stdio server：降级（不注册）且留下 409 `direct_requires_remote`。
    #[tokio::test]
    async fn stdio_direct_is_refused_with_stable_code() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Stdio, None),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("echo", ToolBinding::Direct)],
            &[("echo", "回显")],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        assert!(surface.tools.is_empty(), "stdio 不能 direct");
        let skip = surface
            .skipped
            .iter()
            .find(|skip| skip.server == "demo")
            .expect("要有跳过记录");
        assert_eq!(skip.code(), "placement_sandbox");
        assert_eq!(skip.status(), 409);
        assert_eq!(
            McpDirectError::NotHostPlacement {
                server: "demo".to_owned()
            }
            .status(),
            409
        );
    }

    /// 9) remote server 没配 url → 稳定 503（`mcp_direct_unconfigured`），不 panic。
    #[tokio::test]
    async fn remote_without_url_degrades_with_503() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, None),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("echo", ToolBinding::Direct)],
            &[("echo", "回显")],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        assert!(surface.tools.is_empty());
        let skip = surface
            .skipped
            .iter()
            .find(|skip| skip.server == "demo")
            .expect("要有跳过记录");
        assert_eq!(skip.code(), "mcp_direct_unconfigured");
        assert_eq!(skip.status(), 503);
    }

    /// 10) 结果 > 256 KiB → 落文件、只回相对路径；文件内容就是完整结果。
    #[tokio::test]
    async fn oversized_result_spills_to_file() {
        let text = "a".repeat(RESULT_MAX_BYTES + 1024);
        let (url, _fake, _handle) =
            start_fake(move |_body| json!({"content": [{"type": "text", "text": text.clone()}]}))
                .await;
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, Some(&url)),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("big", ToolBinding::Direct)],
            &[("big", "大结果")],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let tool = tool_named(&surface, "demo__big");
        let output = tool.call(&tool_ctx(), json!({})).await.expect("调用成功");
        let rendered: Value = serde_json::from_str(&output.content).expect("落盘摘要 JSON");
        assert_eq!(rendered["truncated"], json!(true));
        assert_eq!(rendered["bytes"], json!(RESULT_MAX_BYTES + 1024));
        let relative = rendered["path"].as_str().expect("回相对路径");
        assert!(relative.starts_with(MCP_RESULTS_RELPATH), "{relative}");
        let path = state
            .workspace_root_for_id(workspace_id)
            .await
            .join(relative);
        let stored = std::fs::read_to_string(&path).expect("结果文件应存在");
        assert_eq!(stored.len(), RESULT_MAX_BYTES + 1024);
        assert!(stored.bytes().all(|byte| byte == b'a'));
    }

    /// 10b) MCP 图片块：base64 不进模型文本，提升成 ImageCapture 认得的制品。
    #[tokio::test]
    async fn image_content_becomes_an_artifact_not_base64_text() {
        let (url, _fake, _handle) = start_fake(|_body| {
            json!({"content": [
                {"type": "text", "text": "Took a screenshot"},
                {"type": "image", "data": "QUJD", "mimeType": "image/png"},
            ]})
        })
        .await;
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, Some(&url)),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("shot", ToolBinding::Direct)],
            &[("shot", "截图")],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let tool = tool_named(&surface, "demo__shot");
        let output = tool.call(&tool_ctx(), json!({})).await.expect("调用成功");
        assert!(output.content.contains("Took a screenshot"));
        assert!(
            !output.content.contains("QUJD"),
            "base64 不能进模型文本: {}",
            output.content
        );
        let artifact = output.artifact.expect("应有图片制品");
        assert_eq!(artifact["images"][0]["type"], json!("image"));
        assert_eq!(artifact["images"][0]["media_type"], json!("image/png"));
        assert_eq!(
            artifact["images"][0]["data"],
            json!("data:image/png;base64,QUJD")
        );
    }

    /// 11) vault header：只带这个 server 引用的 key；没引用的密钥不外泄。
    #[tokio::test]
    async fn vault_headers_only_include_referenced_keys() {
        let (url, fake, _handle) =
            start_fake(|_body| json!({"structuredContent": {"result": "ok"}})).await;
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;
        let sealed = state.secrets.seal("s3cret").expect("加密");
        state
            .stores
            .mcp
            .create_user_secret("alice", "X-Api-Key", sealed, "sha256:x".to_owned(), "")
            .await
            .expect("写 vault");
        let sealed = state.secrets.seal("do-not-send").expect("加密");
        state
            .stores
            .mcp
            .create_user_secret("alice", "Other-Key", sealed, "sha256:y".to_owned(), "")
            .await
            .expect("写 vault");

        let mut draft = server_draft("demo", McpTransport::Http, Some(&url));
        draft.header_refs = vec!["X-Api-Key".to_owned()];
        let key = add_server(&state, workspace_id, draft).await;
        set_tools(
            &state,
            &key,
            &[("whoami", ToolBinding::Direct)],
            &[("whoami", "读身份")],
        )
        .await;

        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let tool = tool_named(&surface, "demo__whoami");
        tool.call(&tool_ctx(), json!({})).await.expect("调用成功");

        let seen = fake.seen.lock().expect("假 server 锁未被毒化");
        let header = seen
            .headers
            .iter()
            .find_map(|headers| headers.get("x-api-key"))
            .expect("要带上 X-Api-Key");
        assert_eq!(header.to_str().expect("合法 header"), "s3cret");
        assert!(
            seen.headers
                .iter()
                .all(|headers| headers.get("other-key").is_none()),
            "没被这个 server 引用的密钥不得发出"
        );
    }

    /// 12) `both` 的集成：wrapper（import 面）与 JSON 工具同时在，JSON 调用可用。
    #[tokio::test]
    async fn both_tool_has_wrapper_and_json_call() {
        let (url, _fake, _handle) =
            start_fake(|_body| json!({"structuredContent": {"result": {"echo": "hi"}}})).await;
        let dir = TempDir::new().expect("临时目录");
        let data_dir = dir.path().to_path_buf();
        let state = AppState::builder(test_settings(data_dir.clone()), None)
            .without_sandbox()
            .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
            .with_exec(Arc::new(LocalExecServer::new(
                ExecPolicy::default(),
                data_dir.clone(),
            )) as Arc<dyn ExecServer>)
            .build();
        let workspace_id = home(&state, "alice").await;
        let key = add_server(
            &state,
            workspace_id,
            server_draft("demo", McpTransport::Http, Some(&url)),
        )
        .await;
        set_tools(
            &state,
            &key,
            &[("Echo", ToolBinding::Both)],
            &[("Echo", "回显")],
        )
        .await;

        // import 面：T3 的 overlay 仍然生成 wrapper（both = 两条路都在）。
        if roostbot_mcp_overlay::python_available() {
            let outcome = crate::mcp_overlay::install_workspace_tools(&state, workspace_id)
                .await
                .expect("安装 overlay");
            assert!(matches!(
                outcome,
                roostbot_mcp_overlay::install::InstallOutcome::Installed(_)
            ));
            let layout = OverlayLayout::new(
                state
                    .workspace_root_for_id(workspace_id)
                    .await
                    .to_string_lossy(),
            );
            let module = std::fs::read_to_string(layout.union_module("demo")).expect("wrapper");
            assert!(module.contains("call_tool"), "{module}");
            assert!(module.contains("Echo"), "{module}");
        } else {
            eprintln!("skipping wrapper half: python3 不可用（reconcile 需要它）");
        }

        // JSON 面：同一个工具也在直接工具面上，并且能真的调用。
        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        assert_eq!(surface.specs().len(), 1);
        assert_eq!(surface.specs()[0].name, "demo__Echo");
        let tool = tool_named(&surface, "demo__Echo");
        let output = tool.call(&tool_ctx(), json!({})).await.expect("调用成功");
        assert!(output.content.contains("hi"), "{}", output.content);

        // T1 的拆分口径：both 同时进 sandbox 与 direct。
        let split = split_tools([("Echo", ToolBinding::Both)]);
        assert_eq!(split.sandbox, vec!["Echo"]);
        assert_eq!(split.direct, vec!["Echo"]);
    }

    /// 14) 继承来的用户级 server 也进直接工具面；同名时工作区级胜出（与 T3 一致）。
    #[tokio::test]
    async fn inherited_user_server_is_direct_and_workspace_wins() {
        let dir = TempDir::new().expect("临时目录");
        let state = test_state(dir.path().to_path_buf());
        let workspace_id = home(&state, "alice").await;

        state
            .stores
            .mcp_user
            .create_server(
                "alice",
                UserMcpServerDraft {
                    name: "shared".to_owned(),
                    transport: McpTransport::Http,
                    command: None,
                    args: Vec::new(),
                    env_refs: Vec::new(),
                    url: Some("http://127.0.0.1:9/user".to_owned()),
                    header_refs: Vec::new(),
                    enabled: true,
                    new_workspaces: true,
                    description: String::new(),
                    instruction: String::new(),
                    tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
                    placement: roostbot_store::McpPlacement::Host,
                    discovery_uses_secrets: false,
                },
            )
            .await
            .expect("建用户级 server");
        let user_key = McpServerKey::user("alice", "shared");
        set_tools(
            &state,
            &user_key,
            &[("ping", ToolBinding::Direct)],
            &[("ping", "用户级")],
        )
        .await;

        // 只有用户级 server 时：它进直接工具面。
        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        assert_eq!(surface.specs().len(), 1);
        assert_eq!(surface.specs()[0].name, "shared__ping");
        let known = crate::tool_surface::known_surface(&state, workspace_id, "alice")
            .await
            .expect("read inherited catalog");
        assert!(known.synced_servers.contains("shared"));
        assert!(known.tools.contains("shared__ping"));

        // 同名的工作区级 server 覆盖它（更具体的作用域胜出）。
        let workspace_key = add_server(
            &state,
            workspace_id,
            server_draft("shared", McpTransport::Http, Some("http://127.0.0.1:9/ws")),
        )
        .await;
        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        assert!(surface.specs().is_empty());
        let known = crate::tool_surface::known_surface(&state, workspace_id, "alice")
            .await
            .expect("read unsynced workspace catalog");
        assert!(known.servers.contains("shared"));
        assert!(!known.synced_servers.contains("shared"));
        assert!(!known.tools.contains("shared__ping"));
        let mut settings = roostbot_protocol::tool_surface::WorkspaceToolSettings {
            disabled_tools: vec!["shared__pong".to_owned()],
            ..Default::default()
        };
        crate::tool_surface::validate(&mut settings, &known)
            .expect("an unsynced workspace server allows preconfiguration");

        set_tools(
            &state,
            &workspace_key,
            &[("pong", ToolBinding::Direct)],
            &[("pong", "工作区级")],
        )
        .await;
        let surface = resolve_direct_tools(&state, workspace_id, None, &TurnTools::default()).await;
        let names: Vec<String> = surface.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(names, vec!["shared__pong"]);
        let known = crate::tool_surface::known_surface(&state, workspace_id, "alice")
            .await
            .expect("read synced workspace catalog");
        assert!(known.synced_servers.contains("shared"));
        assert!(known.tools.contains("shared__pong"));
        assert!(!known.tools.contains("shared__ping"));
    }

    /// 13) 错误 code / 状态码是稳定契约。
    #[test]
    fn stable_error_codes_and_statuses() {
        assert_eq!(
            McpDirectError::ToolNotFound("x".to_owned()).code(),
            "tool_not_found"
        );
        assert_eq!(McpDirectError::ToolNotFound("x".to_owned()).status(), 404);
        assert_eq!(
            McpDirectError::Transport("x".to_owned()).code(),
            "transport"
        );
        assert_eq!(
            McpDirectError::ServerError("x".to_owned()).code(),
            "server_error"
        );
        assert_eq!(
            McpDirectError::Unconfigured {
                server: "s".to_owned(),
                reason: "no url".to_owned(),
            }
            .status(),
            503
        );
    }

    #[derive(Debug, Default)]
    struct RecordingBroker {
        asked: AtomicUsize,
    }

    #[async_trait]
    impl ApprovalBroker for RecordingBroker {
        async fn request(
            &self,
            _request: ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            panic!("终态中断路径不阻塞等作答：产品路径只调 `open`");
        }

        async fn open(&self, _request: &ApprovalRequest) -> Result<(), ApprovalError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// 用例结束时清掉 `browser` 的进程内覆盖（断言失败时也执行）。
    struct BrowserOverrideReset;

    impl Drop for BrowserOverrideReset {
        fn drop(&mut self) {
            let _ = crate::routes::features::test_override("browser", None);
        }
    }

    /// 浏览器内置 server：配了端点、且开关打开，才进**这条线程**的直接工具面。
    ///
    /// 不需要工具快照：这里断言的是 catalog 的 `server` 行（"去哪儿拨"），
    /// 不是 `tools/list` 的结果（浏览器快照的同步在下一批）。
    #[tokio::test]
    // 覆盖表是进程级的：整段用例（含 await）都要串行。`#[tokio::test]` 默认是
    // current_thread 运行时，跨 await 持 std Mutex 不会死锁；这里持有的是
    // **测试串行锁**，不是被保护数据的锁。
    #[allow(clippy::await_holding_lock)]
    async fn a_configured_browser_joins_the_thread_surface_only_when_enabled() {
        let _serial = crate::routes::features::TEST_OVERRIDE_LOCK
            .lock()
            .expect("覆盖表测试锁未被毒化");
        let _reset = BrowserOverrideReset;
        let _ = crate::routes::features::test_override("browser", None);

        let dir = std::env::temp_dir().join(format!("roostbot-mcp-browser-{}", Uuid::now_v7()));
        let state = AppState::builder(test_settings(dir.clone()), None)
            .without_sandbox()
            .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
            .with_browser_mcp_config(
                crate::browser_mcp::BrowserMcpConfig::parse("http://127.0.0.1:18931/mcp")
                    .expect("端点合法"),
            )
            .build();
        let workspace_id = home(&state, "user-alice").await;

        // 默认关闭：端点配了也不进工具面。
        let catalog = direct_catalog(&state, workspace_id, None).await;
        assert!(
            catalog
                .servers
                .iter()
                .all(|server| server.name() != "browser"),
            "feature.browser 默认 false，不该注册"
        );

        // 打开开关：注册成 http server，端点是配置值，没有 vault header。
        let _ = crate::routes::features::test_override("browser", Some(true));
        let catalog = direct_catalog(&state, workspace_id, None).await;
        let browser = catalog
            .servers
            .iter()
            .find(|server| server.name() == crate::browser::BROWSER_MCP_SERVER_NAME)
            .expect("开关打开后应有 browser server");
        assert_eq!(browser.transport, McpTransport::Http);
        assert_eq!(browser.url.as_deref(), Some("http://127.0.0.1:18931/mcp"));
        assert!(browser.header_refs.is_empty(), "浏览器端点不带凭据");

        // 没有端点：开关打开也不注册（能力关闭）。
        let no_config = AppState::builder(test_settings(dir.join("no-config")), None)
            .without_sandbox()
            .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
            .build();
        let workspace_id = home(&no_config, "user-alice").await;
        let catalog = direct_catalog(&no_config, workspace_id, None).await;
        assert!(
            catalog
                .servers
                .iter()
                .all(|server| server.name() != "browser"),
            "没配端点时不该注册"
        );
    }

    /// 假发现：固定返回两个浏览器工具，记录拨号次数（离网）。
    #[derive(Debug, Default)]
    struct BrowserDiscovery {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::mcp_oauth::McpToolDiscovery for BrowserDiscovery {
        async fn discover(
            &self,
            _server_url: &str,
            _access_token: &str,
        ) -> Result<Vec<SnapshotToolDraft>, crate::mcp_oauth::McpDiscoveryError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                SnapshotToolDraft::new("browser_navigate", "打开页面", json!({"type": "object"})),
                SnapshotToolDraft::new(
                    "browser_take_screenshot",
                    "截图",
                    json!({"type": "object"}),
                ),
            ])
        }
    }

    /// `tools/list` 同步之后，`browser__*` 工具真的出现在 direct 面（P2 的缺口）。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn browser_tools_reach_the_direct_surface_after_a_tools_list_sync() {
        let _serial = crate::routes::features::TEST_OVERRIDE_LOCK
            .lock()
            .expect("覆盖表测试锁未被毒化");
        let _reset = BrowserOverrideReset;
        let _ = crate::routes::features::test_override("browser", Some(true));
        let discovery = Arc::new(BrowserDiscovery::default());
        let dir =
            std::env::temp_dir().join(format!("roostbot-mcp-browser-tools-{}", Uuid::now_v7()));
        let state = AppState::builder(test_settings(dir), None)
            .without_sandbox()
            .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
            .with_browser_mcp_config(
                crate::browser_mcp::BrowserMcpConfig::parse("http://127.0.0.1:18931/mcp")
                    .expect("端点合法"),
            )
            .with_mcp_discovery(
                Arc::clone(&discovery) as Arc<dyn crate::mcp_oauth::McpToolDiscovery>
            )
            .build();
        let workspace_id = home(&state, "user-alice").await;

        let names = |specs: Vec<roostbot_agent::tool::ToolSpec>| -> Vec<String> {
            let mut names: Vec<String> = specs
                .iter()
                .map(|spec| spec.name.clone())
                .filter(|name| name.starts_with("browser__"))
                .collect();
            names.sort();
            names
        };
        let first =
            names(direct_tools_for(&state, workspace_id, None, &TurnTools::default()).await);
        assert_eq!(
            first,
            vec![
                "browser__browser_navigate".to_owned(),
                "browser__browser_take_screenshot".to_owned()
            ]
        );
        assert_eq!(
            discovery.calls.load(Ordering::SeqCst),
            1,
            "一次同步之后就命中快照"
        );
        let second =
            names(direct_tools_for(&state, workspace_id, None, &TurnTools::default()).await);
        assert_eq!(second, first);
        assert_eq!(
            discovery.calls.load(Ordering::SeqCst),
            1,
            "快照已同步，第二次装配不该再拨号"
        );
    }
}

//! MCP 配置面：工作区级（批次 5a）+ 用户级 / 内置目录 / OAuth 最小面（批次 5b）。
//! 契约 `docs/contracts/mcp.md`。
//!
//! MCP server 真正跑在用户沙箱里（ADR 0011），控制面不 spawn 进程，因此：
//! - `discover`（issue #256）真连：remote 在控制面 probe，stdio 在沙箱里起；没有
//!   执行面时回 `status: "pending"`（**不伪造**工具清单）。`probe` / 内置 `tools`
//!   仍需沙箱，没有执行面回 **503 `sandbox_not_ready`**；
//! - `GET .../tools` 只回缓存（可能是空数组）+ `synced_at`；
//! - `oauth/start` 在部署没配 OAuth 时 **503 `mcp_oauth_unconfigured`**；
//! - OAuth 的**完整** 5 条（start-pending / upload / callback / refresh-schemas /
//!   disconnect）在 `routes/mcp_oauth.rs`。
//!
//! 两种作用域共用 `mcp_servers` 表（`scope='workspace'|'user'`，迁移 `0027_user_mcp.sql`）：
//! 工作区级路由只碰 `workspace_id = $1` 的行，用户级只碰 `scope='user' and user_id = $1`，
//! 两边查询互不串（用户级行的 `workspace_id` 是 `NULL`）。
//!
//! 密钥安全：`env_refs` / `header_refs` 只含 secret 名；值在 vault（密文 + 指纹），
//! 响应与 `Debug` 里都不会出现明文，`reveal` **永不做**。

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use roostbot_store::{
    BindingSettings, BindingSource, DiscoveryRecord, DiscoveryStatus, MAX_SERVERS_PER_WORKSPACE,
    MAX_USER_SERVERS, McpPlacement, McpServer, McpServerDraft, McpServerKey, McpStoreError,
    McpToolExposureMode, McpTransport, ToolBinding, ToolSnapshot, UserMcpBinding, UserMcpServer,
    UserMcpServerDraft, classify_tool, resolve_tool, revokes_approval_rules,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::mcp::McpError;
use crate::mcp_surface::{MCP_OAUTH_STATE_TTL_SECONDS, valid_server_name};
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, patch, post, put};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    // MCP：工作区级配置（批次 5a，docs/contracts/mcp.md §3 的前 14 条）
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/mcp/servers",
        || get(list_workspace_servers),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/mcp/servers",
        || post(create_server),
    ),
    route(
        Method::PUT,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}",
        || put(update_server),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}",
        || delete(delete_server),
    ),
    route(
        Method::PATCH,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/enabled",
        || patch(set_server_enabled),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/import",
        || post(import_servers),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/discover",
        || post(discover_server),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/tools",
        || get(server_tools),
    ),
    // MCP：跨工作区汇总与试连
    route(Method::GET, "/api/v1/mcp/servers", || get(list_all_servers)),
    route(Method::POST, "/api/v1/mcp/servers/probe", || {
        post(probe_server)
    }),
    // 券商 MCP 目录（issue #201）：编进二进制的注册表 + 每用户开关。
    // `enabled` 落在用户级 `mcp_servers` 行上（首次 PATCH 时创建），没有第二份
    // 真相；图标按名字生成、可缓存、不读用户数据（iframe / `<img>` 不带 Bearer）。
    route(Method::GET, "/api/v1/mcp/brokerages", || {
        get(list_brokerages)
    }),
    route(
        Method::PATCH,
        "/api/v1/mcp/brokerages/{name}/enabled",
        || patch(set_brokerage_enabled),
    ),
    route(Method::GET, "/api/v1/mcp/brokerages/{name}/icon", || {
        get(brokerage_icon)
    }),
    // MCP：用户级 server（批次 5b，跨工作区；`scope='user'`，不绑工作区）。
    // `GET /mcp/vault/secrets/{name}/reveal` 仍**不做**（密钥永不回显）→ 404。
    route(Method::POST, "/api/v1/mcp/servers", || {
        post(create_user_server)
    }),
    route(Method::POST, "/api/v1/mcp/servers/import", || {
        post(import_user_servers)
    }),
    route(Method::PUT, "/api/v1/mcp/servers/{name}", || {
        put(update_user_server)
    }),
    route(Method::DELETE, "/api/v1/mcp/servers/{name}", || {
        delete(delete_user_server)
    }),
    route(Method::PATCH, "/api/v1/mcp/servers/{name}/enabled", || {
        patch(set_user_server_enabled)
    }),
    route(Method::PATCH, "/api/v1/mcp/servers/{name}/binding", || {
        patch(set_user_server_binding)
    }),
    route(
        Method::PATCH,
        "/api/v1/mcp/servers/{name}/new-workspaces",
        || patch(set_user_server_new_workspaces),
    ),
    route(Method::GET, "/api/v1/mcp/servers/{name}/tools", || {
        get(user_server_tools)
    }),
    // 用户级发现（issue #286 补上 ADR 0042 里记的缺口）：Composio 这类 connector
    // 在上游完成 OAuth 之后可以重拉一次 `tools/list`，不必等修改配置。
    route(Method::POST, "/api/v1/mcp/servers/{name}/discover", || {
        post(discover_user_server)
    }),
    // MCP OAuth 的 `start`（"返回待授权 URL，或者 503"）。另外 5 条在
    // `routes/mcp_oauth.rs`（start-pending / upload / callback / refresh-schemas /
    // disconnect），本模块只注册 `start` 以免路径表分裂。
    route(
        Method::POST,
        "/api/v1/mcp/servers/{name}/oauth/start",
        || post(start_user_server_oauth),
    ),
    // MCP：内置服务目录（静态清单 + 每用户开关）。
    route(Method::GET, "/api/v1/mcp/builtin-servers", || {
        get(list_builtin_servers)
    }),
    route(
        Method::PATCH,
        "/api/v1/mcp/builtin-servers/{name}/enabled",
        || patch(set_builtin_enabled),
    ),
    route(
        Method::GET,
        "/api/v1/mcp/builtin-servers/{name}/tools",
        || get(builtin_server_tools),
    ),
    // 预设目录：随仓库走的 `assets/mcp/*.json` + 编进二进制的迁移包清单。
    // 默认 disabled 的预设也列出来（带 `disabled_reason`），但不进工具面。
    route(Method::GET, "/api/v1/mcp/presets", || get(list_presets)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// server 名：进 URL 路径，只允许小写与 `_-`。
pub const SERVER_NAME_PATTERN: &str = "^[a-z0-9][a-z0-9_-]{0,63}$";

/// 响应视图：配置 + 缓存计数。**不含任何密钥值**。
#[derive(Debug, Clone, Serialize)]
pub struct ServerView {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_refs: Vec<String>,
    pub url: Option<String>,
    pub header_refs: Vec<String>,
    pub enabled: bool,
    pub tools_count: usize,
    pub tools_synced_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// 进 prompt 的说明 / 指令（issue #254；builtin 行取部署清单的 description）。
    pub description: String,
    pub instruction: String,
    /// 工具暴露形态：`summary` / `detailed`。
    pub tool_exposure_mode: String,
    /// 执行放置：`host` | `sandbox`（issue #256）。
    pub placement: String,
    /// `tools/list` 发现时是否带 vault 凭据（issue #256）。
    pub discovery_uses_secrets: bool,
    /// 行级配置版本（`mcp_servers.version`；builtin tombstone 没有行版本 → 0）。
    pub config_version: u64,
    /// `env_refs` / `header_refs` 里在该用户 vault 中不存在的名字（空 = 引用齐全）。
    ///
    /// 缺失时这个 server 不应被启动（契约 #254）；`enabled=false` 的行也会带出来，
    /// 让前端在开启前就知道缺哪几个 secret。
    pub missing_secrets: Vec<String>,
    /// `"workspace"` = 该工作区自有；`"user"` = 用户级继承（`new_workspaces=true`）；
    /// `"builtin"` = 部署清单里的内置 server（workspace 级状态由 tombstone 表达）。
    /// 工作区级路由自己产出的行永远是 `workspace`，这个字段是纯增量。
    pub source: &'static str,
    /// 只有被显式禁用的行才有：`"workspace"` = 本工作区关掉，
    /// `"user"` = 账号级关掉（workspace 不能撤销）。
    pub disabled_scope: Option<&'static str>,
}

impl ServerView {
    fn of(server: &McpServer) -> Self {
        Self {
            workspace_id: server.workspace_id,
            name: server.name.clone(),
            transport: server.transport,
            command: server.command.clone(),
            args: server.args.clone(),
            env_refs: server.env_refs.clone(),
            url: server.url.clone(),
            header_refs: server.header_refs.clone(),
            enabled: server.enabled,
            tools_count: server.tools.len(),
            tools_synced_at: server.tools_synced_at.clone(),
            created_at: server.created_at.clone(),
            updated_at: server.updated_at.clone(),
            description: server.description.clone(),
            instruction: server.instruction.clone(),
            tool_exposure_mode: server.tool_exposure_mode.as_str().to_owned(),
            placement: server.placement.as_str().to_owned(),
            discovery_uses_secrets: server.discovery_uses_secrets,
            config_version: server.version,
            missing_secrets: Vec::new(),
            source: "workspace",
            disabled_scope: None,
        }
    }

    /// 用户级 server 在工作区列表里的投影：`workspace_id` 用被查询的工作区，
    /// `source` 标 `"user"`（前端据此区分"自有"与"继承"）。
    fn inherited(server: &UserMcpServer, workspace_id: WorkspaceId) -> Self {
        Self {
            workspace_id,
            name: server.name.clone(),
            transport: server.transport,
            command: server.command.clone(),
            args: server.args.clone(),
            env_refs: server.env_refs.clone(),
            url: server.url.clone(),
            header_refs: server.header_refs.clone(),
            enabled: server.enabled,
            tools_count: server.tools.len(),
            tools_synced_at: server.tools_synced_at.clone(),
            created_at: server.created_at.clone(),
            updated_at: server.updated_at.clone(),
            description: server.description.clone(),
            instruction: server.instruction.clone(),
            tool_exposure_mode: server.tool_exposure_mode.as_str().to_owned(),
            placement: server.placement.as_str().to_owned(),
            discovery_uses_secrets: server.discovery_uses_secrets,
            config_version: server.version,
            missing_secrets: Vec::new(),
            source: "user",
            // 账号级关闭的用户级 server：工作区里只能看，不能打开。
            disabled_scope: (!server.enabled).then_some("user"),
        }
    }

    /// 部署清单里的内置 server 在工作区列表里的投影。
    ///
    /// 定义（command/args/url/description）来自清单，DB 里只有 tombstone；
    /// `enabled` 是**有效值**：账号开关 × 本工作区 tombstone。
    fn builtin(
        server: &crate::mcp_surface::BuiltinMcpServer,
        workspace_id: WorkspaceId,
        enabled: bool,
        disabled_scope: Option<&'static str>,
    ) -> Self {
        Self {
            workspace_id,
            name: server.name.clone(),
            transport: server.transport,
            command: server.command.clone(),
            args: server.args.clone(),
            env_refs: Vec::new(),
            url: server.url.clone(),
            header_refs: Vec::new(),
            enabled,
            tools_count: 0,
            tools_synced_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            description: server.description.clone(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary.as_str().to_owned(),
            // 内置 server 的进程/端点由部署清单决定；stdio 内置项只能在沙箱里起。
            placement: crate::mcp_surface::default_placement(server.transport, false)
                .as_str()
                .to_owned(),
            discovery_uses_secrets: false,
            config_version: 0,
            missing_secrets: Vec::new(),
            source: "builtin",
            disabled_scope,
        }
    }
}

/// `GET /api/v1/mcp/servers` 的跨工作区汇总行。
///
/// 除汇总用的 `workspace_id` 外，其余键按前端 `CatalogServer`
///（`ChatAgent/utils/api/mcp.ts`）补齐：`command/args/url/env_refs/header_refs/
/// created_at/updated_at` 直接来自 server 行。`description`/`instruction`/
/// `tool_exposure_mode` 在 v1 没有存储列（也没有解析 `mcpServers` JSON 的字段），
/// 给空串而不是编一个值；前端这三项是非空 string，空串表示"未配置"。
#[derive(Debug, Clone, Serialize)]
pub struct ServerSummaryView {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub env_refs: Vec<String>,
    pub header_refs: Vec<String>,
    pub description: String,
    pub instruction: String,
    pub tool_exposure_mode: String,
    pub placement: String,
    pub discovery_uses_secrets: bool,
    pub enabled: bool,
    pub tools_count: usize,
    pub created_at: String,
    pub updated_at: String,
}

impl ServerSummaryView {
    fn of(server: &McpServer) -> Self {
        Self {
            workspace_id: server.workspace_id,
            name: server.name.clone(),
            transport: server.transport,
            command: server.command.clone(),
            args: server.args.clone(),
            url: server.url.clone(),
            env_refs: server.env_refs.clone(),
            header_refs: server.header_refs.clone(),
            description: server.description.clone(),
            instruction: server.instruction.clone(),
            tool_exposure_mode: server.tool_exposure_mode.as_str().to_owned(),
            placement: server.placement.as_str().to_owned(),
            discovery_uses_secrets: server.discovery_uses_secrets,
            enabled: server.enabled,
            tools_count: server.tools.len(),
            created_at: server.created_at.clone(),
            updated_at: server.updated_at.clone(),
        }
    }
}

/// `GET .../{name}/tools` 的一条工具。
///
/// `binding` / `source` 是**当前**解析结果（不是快照写入时的历史值）：
/// 用户改了 override 或预设，下一次 GET 立刻反映，不需要重新发现。
#[derive(Debug, Serialize)]
pub struct ToolView {
    pub name: String,
    /// 与绑定/relay/wrapper 比较时用的折叠名（`roostbot_core::mcp::fold_tool_name`）。
    pub folded_name: String,
    pub description: String,
    /// server 给的 input schema（原样透出）。
    pub schema: serde_json::Value,
    pub binding: ToolBinding,
    /// `user|preset|group|default|policy`。
    pub source: BindingSource,
}

/// `GET .../{name}/tools`：快照 + 每工具绑定 + 同步时间。
///
/// `synced_at == null` 表示这个 server **从未同步过**（快照表里没有行）。
/// 选择是"200 + 空数组 + null"，与旧契约同形：server 存在但还没有发现结果，
/// 不是 404——详情页要能打开一个未同步的 server。
#[derive(Debug, Serialize)]
pub struct ToolsView {
    /// 前端 `getMcpCatalogServerTools` 读 `server_name`（旧响应没有这个键）。
    pub server_name: String,
    pub tools: Vec<ToolView>,
    /// 前端 `order_modes`（该 vendor 支持的订单类型）。v1 不接券商 →
    /// 空数组，不是编造的订单模式。
    pub order_modes: Vec<&'static str>,
    /// 快照时间：`synced_at` 的改名别名，两个键同值；从未同步过都是 null。
    pub discovered_at: Option<String>,
    /// 旧键，保留。
    pub synced_at: Option<String>,
}

/// 快照 + 当前设置 → 端点视图。两条作用域共用，保证同一个工具在两处算出同一个答案。
fn snapshot_view(snapshot: &ToolSnapshot, settings: &BindingSettings) -> Vec<ToolView> {
    snapshot
        .tools
        .iter()
        .map(|tool| {
            // v1 没有组/vendor 策略：group=None，所有工具都是 Standard。
            let resolved = resolve_tool(&tool.name, settings, None, classify_tool(&tool.name));
            ToolView {
                folded_name: tool.folded_name.clone(),
                name: tool.name.clone(),
                description: tool.description.clone(),
                schema: tool.schema.clone(),
                binding: resolved.binding,
                source: resolved.source,
            }
        })
        .collect()
}

/// 建 / 改 server 的请求体。`transport` 用字符串接收，非法值才能回 400 对象体
/// （而不是 serde 的 422 文本）。
#[derive(Debug, Default, Deserialize)]
pub struct ServerBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_refs: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub header_refs: Vec<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 只对用户级 server 有意义：之后新建的工作区是否自动带上它。
    /// 工作区级创建会忽略这个字段（库里有 check 拒绝它出现在 scope='workspace'）。
    #[serde(default)]
    pub new_workspaces: bool,
    /// 进 prompt 的说明 / 指令（issue #254）。
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub instruction: String,
    /// `summary`（默认）/ `detailed`；兼容 `compact` / `full` 两种历史拼写。
    #[serde(default)]
    pub tool_exposure_mode: Option<String>,
    /// 执行放置：`host` | `sandbox`；缺省按 transport（stdio→sandbox，remote→host）。
    #[serde(default)]
    pub placement: Option<String>,
    /// 发现时是否带 vault 凭据；默认 false（不把密钥发给还没被信任的 server）。
    #[serde(default)]
    pub discovery_uses_secrets: bool,
}

const fn default_enabled() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct EnabledBody {
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `import` 的请求体：既接受裸数组，也接受 `{"servers": [...]}`。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ImportBody {
    Array(Vec<ServerBody>),
    Wrapped { servers: Vec<ServerBody> },
}

impl ImportBody {
    fn into_entries(self) -> Vec<ServerBody> {
        match self {
            Self::Array(entries) | Self::Wrapped { servers: entries } => entries,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ProbeQuery {
    #[serde(default)]
    pub workspace_id: Option<String>,
}

/// 配置校验错误。`code()` 是契约里的机器可读码，`reason()` 给 import 的
/// `import_invalid.reason` 用。
#[derive(Debug)]
enum ConfigError {
    InvalidTransport(String),
    CommandRequired,
    UrlRequired(McpTransport),
    InvalidToolExposureMode(String),
    InvalidPlacement(crate::mcp_surface::PlacementError),
}

impl ConfigError {
    const fn code(&self) -> &'static str {
        match self {
            Self::InvalidTransport(_) => "invalid_transport",
            Self::CommandRequired => "command_required",
            Self::UrlRequired(_) => "url_required",
            Self::InvalidToolExposureMode(_) => "invalid_tool_exposure_mode",
            Self::InvalidPlacement(err) => err.code(),
        }
    }

    fn reason(&self) -> String {
        match self {
            Self::InvalidTransport(raw) => {
                format!("transport 必须是 stdio/sse/http 之一，收到 {raw}")
            }
            Self::CommandRequired => "transport=stdio 时 command 必填".to_owned(),
            Self::UrlRequired(transport) => {
                format!("transport={transport} 时 url 必填")
            }
            Self::InvalidToolExposureMode(raw) => {
                format!("tool_exposure_mode 必须是 summary/detailed（或 compact/full），收到 {raw}")
            }
            Self::InvalidPlacement(err) => err.reason(),
        }
    }

    fn into_mcp_error(self) -> McpError {
        let code = self.code();
        let detail = match self {
            Self::InvalidTransport(raw) => json!({ "code": code, "transport": raw }),
            Self::CommandRequired => {
                json!({ "code": code, "transport": McpTransport::Stdio.as_str() })
            }
            Self::UrlRequired(transport) => {
                json!({ "code": code, "transport": transport.as_str() })
            }
            Self::InvalidToolExposureMode(raw) => {
                json!({ "code": code, "tool_exposure_mode": raw })
            }
            Self::InvalidPlacement(err) => {
                json!({ "code": code, "message": err.reason() })
            }
        };
        McpError::bad_request(detail)
    }
}

impl ServerBody {
    /// 校验 transport / command / url / placement 并转成写入用的 draft。
    ///
    /// `fallback_placement`：PUT 时传旧值（缺省 = 保持不变），创建时传 `None`
    /// （按 transport 取默认；stdio 只能是 sandbox）。
    fn into_draft(
        self,
        name: String,
        fallback_placement: Option<McpPlacement>,
    ) -> Result<McpServerDraft, ConfigError> {
        let transport = McpTransport::parse(&self.transport)
            .ok_or_else(|| ConfigError::InvalidTransport(self.transport.clone()))?;
        let command = self.command.filter(|value| !value.trim().is_empty());
        let url = self.url.filter(|value| !value.trim().is_empty());
        match transport {
            McpTransport::Stdio if command.is_none() => {
                return Err(ConfigError::CommandRequired);
            }
            McpTransport::Sse | McpTransport::Http if url.is_none() => {
                return Err(ConfigError::UrlRequired(transport));
            }
            _ => {}
        }
        let tool_exposure_mode = match self.tool_exposure_mode.as_deref() {
            None | Some("") => McpToolExposureMode::Summary,
            Some(raw) => McpToolExposureMode::parse(raw)
                .ok_or_else(|| ConfigError::InvalidToolExposureMode(raw.to_owned()))?,
        };
        let fallback = fallback_placement
            .unwrap_or_else(|| crate::mcp_surface::default_placement(transport, false));
        let placement =
            crate::mcp_surface::resolve_placement(transport, self.placement.as_deref(), fallback)
                .map_err(ConfigError::InvalidPlacement)?;
        Ok(McpServerDraft {
            name,
            transport,
            command,
            args: self.args,
            env_refs: self.env_refs,
            url,
            header_refs: self.header_refs,
            enabled: self.enabled,
            description: self.description,
            instruction: self.instruction,
            tool_exposure_mode,
            placement,
            discovery_uses_secrets: self.discovery_uses_secrets,
            // 路由只写用户自己配的 server；插件 fan-out 的 provenance 只在安装路径写。
            source_plugin: None,
        })
    }

    /// 同一个 body 转成用户级 draft（多一个 `new_workspaces`）。
    fn into_user_draft(
        self,
        name: String,
        fallback_placement: Option<McpPlacement>,
    ) -> Result<UserMcpServerDraft, ConfigError> {
        let new_workspaces = self.new_workspaces;
        let draft = self.into_draft(name, fallback_placement)?;
        Ok(UserMcpServerDraft {
            name: draft.name,
            transport: draft.transport,
            command: draft.command,
            args: draft.args,
            env_refs: draft.env_refs,
            url: draft.url,
            header_refs: draft.header_refs,
            enabled: draft.enabled,
            new_workspaces,
            description: draft.description,
            instruction: draft.instruction,
            tool_exposure_mode: draft.tool_exposure_mode,
            placement: draft.placement,
            discovery_uses_secrets: draft.discovery_uses_secrets,
        })
    }
}

/// `workspace_id` 解析失败 → 400 对象体（路径参数格式错）。
pub(crate) fn parse_workspace(raw: &str) -> Result<WorkspaceId, McpError> {
    raw.parse::<WorkspaceId>().map_err(|_| {
        McpError::bad_request(json!({
            "code": "invalid_workspace_id",
            "workspace_id": raw,
        }))
    })
}

fn invalid_server_name(name: &str) -> McpError {
    McpError::bad_request(json!({
        "code": "invalid_name",
        "name": name,
        "pattern": SERVER_NAME_PATTERN,
    }))
}

fn import_invalid(index: usize, reason: impl Into<String>) -> McpError {
    McpError::bad_request(json!({
        "code": "import_invalid",
        "index": index,
        "reason": reason.into(),
    }))
}

/// 沙箱未就绪：discover / probe 的统一 503。
fn sandbox_not_ready(workspace_id: Option<&str>) -> McpError {
    McpError::service_unavailable(json!({
        "code": "sandbox_not_ready",
        "workspace_id": workspace_id,
        "hint": "先启动工作区",
    }))
}

/// `env_refs` / `header_refs` 引用的 secret 必须已存在（值是值，引用是引用）。
///
/// 0030 起 vault 是**用户级**：工作区级 server 的引用也按调用者用户的 vault 校验。
async fn ensure_secret_refs(
    state: &AppState,
    user_id: &str,
    env_refs: &[String],
    header_refs: &[String],
) -> Result<(), McpError> {
    if env_refs.is_empty() && header_refs.is_empty() {
        return Ok(());
    }
    let secrets = state.stores.mcp.list_user_secrets(user_id).await?;
    let existing: HashSet<&str> = secrets.iter().map(|secret| secret.name.as_str()).collect();
    for name in env_refs.iter().chain(header_refs) {
        if !existing.contains(name.as_str()) {
            return Err(McpError::bad_request(json!({
                "code": "secret_missing",
                "name": name,
            })));
        }
    }
    Ok(())
}

fn created_response(location: &str, body: impl IntoResponse) -> Response {
    let mut response = (StatusCode::CREATED, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(location).expect("location 是合法头值"),
    );
    response
}

/// `POST /api/v1/workspaces/{workspace_id}/mcp/servers`
pub async fn create_server(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<ServerBody>,
) -> Result<Response, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let Some(name) = body.name.clone() else {
        return Err(invalid_server_name(""));
    };
    if !valid_server_name(&name) {
        return Err(invalid_server_name(&name));
    }
    let draft = body
        .into_draft(name.clone(), None)
        .map_err(ConfigError::into_mcp_error)?;
    ensure_secret_refs(
        &state,
        &principal.user_id,
        &draft.env_refs,
        &draft.header_refs,
    )
    .await?;

    let server = state.stores.mcp.create_server(workspace_id, draft).await?;
    // overlay 触发点：配置变更后让沙箱里的 wrapper/config 跟上来（best-effort，
    // 失败不阻塞配置写入；下一次 trigger 会重试）。
    crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
    let location = format!("/api/v1/workspaces/{workspace_id}/mcp/servers/{name}");
    Ok(created_response(&location, Json(ServerView::of(&server))))
}

/// `GET /api/v1/workspaces/{workspace_id}/mcp/servers`
///
/// 前端 `EffectiveServerList` 读 `{servers, max_servers}`；旧响应是裸数组
/// （P2b 形状对齐改成对象信封，与用户级列表一致）。
pub async fn list_workspace_servers(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let servers = state.stores.mcp.list_servers(workspace_id).await?;
    // 用户级 server 只继承 `new_workspaces=true` 的那些；同名的以工作区自有为准
    // （更具体的作用域胜出），避免列表里出现两条同名行。
    let inherited = state
        .stores
        .mcp_user
        .list_inherited_servers(&principal.user_id)
        .await?;
    // 内置 server：定义来自部署清单，workspace 级状态是 tombstone；账号级开关
    // 用每用户表（缺行 = 开）。
    let tombstones: HashSet<String> = state
        .stores
        .mcp
        .list_builtin_tombstones(workspace_id)
        .await?
        .into_iter()
        .collect();
    let account_switches = state
        .stores
        .mcp_user
        .builtin_enabled(&principal.user_id)
        .await?;
    // vault 引用只查一次，逐行算 `missing_secrets`（不在循环里打 N 条 SQL）。
    let existing_secrets = user_secret_names(&state, &principal.user_id).await?;
    let config_version = state.stores.mcp.mcp_config_version(workspace_id).await?;

    let owned: HashSet<&str> = servers.iter().map(|server| server.name.as_str()).collect();
    let mut views: Vec<ServerView> = Vec::with_capacity(servers.len() + inherited.len());
    for server in &servers {
        let mut view = ServerView::of(server);
        view.missing_secrets =
            missing_secret_refs(&server.env_refs, &server.header_refs, &existing_secrets);
        views.push(view);
    }
    for server in &inherited {
        if owned.contains(server.name.as_str()) {
            continue;
        }
        let mut view = ServerView::inherited(server, workspace_id);
        view.missing_secrets =
            missing_secret_refs(&server.env_refs, &server.header_refs, &existing_secrets);
        views.push(view);
    }
    for builtin in state.builtin_mcp.servers() {
        if owned.contains(builtin.name.as_str()) {
            continue;
        }
        let (enabled, disabled_scope) =
            effective_builtin_enabled(builtin, &account_switches, &tombstones);
        views.push(ServerView::builtin(
            builtin,
            workspace_id,
            enabled,
            disabled_scope,
        ));
    }
    Ok(Json(json!({
        "servers": views,
        "max_servers": MAX_SERVERS_PER_WORKSPACE,
        "config_version": config_version,
    })))
}

/// `PUT /api/v1/workspaces/{workspace_id}/mcp/servers/{name}`
pub async fn update_server(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
    Json(body): Json<ServerBody>,
) -> Result<Json<ServerView>, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    if !valid_server_name(&name) {
        return Err(invalid_server_name(&name));
    }
    if let Some(requested) = &body.name
        && requested != &name
    {
        return Err(McpError::bad_request(json!({
            "code": "name_mismatch",
            "name": requested,
            "path_name": name,
        })));
    }
    // 先确认资源存在（404 优先），再校验配置与引用。
    let before = state.stores.mcp.get_server(workspace_id, &name).await?;
    let draft = body
        .into_draft(name.clone(), Some(before.placement))
        .map_err(ConfigError::into_mcp_error)?;
    ensure_secret_refs(
        &state,
        &principal.user_id,
        &draft.env_refs,
        &draft.header_refs,
    )
    .await?;

    // 契约 §6：换了 command/url/参数/密钥就是换了能力，approval_rules 必须撤销。
    // 审批表属于批次 3；先把判定记录在日志里，批次 3 落地后在 store 的 update 里接上删除。
    if revokes_approval_rules(&before, &draft) {
        tracing::info!(
            workspace_id = %workspace_id,
            server = %name,
            "MCP 配置变更：批次 3 落地后需按契约 §6 撤销该 server 的 approval_rules"
        );
    }

    let server = state
        .stores
        .mcp
        .update_server(workspace_id, &name, draft)
        .await?;
    crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
    Ok(Json(ServerView::of(&server)))
}

/// `DELETE /api/v1/workspaces/{workspace_id}/mcp/servers/{name}`
pub async fn delete_server(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
) -> Result<StatusCode, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    state.stores.mcp.delete_server(workspace_id, &name).await?;
    // 删除同样要重建 overlay：反注册后链接/文档/配置条目都必须消失。
    crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `PATCH /api/v1/workspaces/{workspace_id}/mcp/servers/{name}/enabled`
pub async fn set_server_enabled(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<ServerView>, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let Some(enabled) = body.enabled else {
        return Err(McpError::bad_request(json!({
            "code": "invalid_enabled",
            "message": "enabled 必须是布尔值",
        })));
    };
    match state.stores.mcp.get_server(workspace_id, &name).await {
        Ok(server) => {
            // 契约 #254：vault 引用缺失 → 明确报错，且**不写入 enabled**。
            // 开启一个缺 secret 的 server 只会在沙箱里启动失败，不如在这里拒绝。
            if enabled {
                ensure_user_secret_refs(
                    &state,
                    &principal.user_id,
                    &server.env_refs,
                    &server.header_refs,
                )
                .await?;
            }
            let server = state
                .stores
                .mcp
                .set_enabled(workspace_id, &name, enabled)
                .await?;
            crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
            Ok(Json(ServerView::of(&server)))
        }
        // 没有 workspace 行：可能是内置 server。内置定义在部署清单里，DB 只落
        // 一条 tombstone（`source='builtin'`）；启用 = 删 tombstone。
        Err(McpStoreError::ServerNotFound(_)) => {
            let Some(builtin) = state.builtin_mcp.get(&name) else {
                return Err(McpError::ServerNotFound(name));
            };
            if !builtin.enabled {
                // 部署清单静态关闭的条目：存在但不可用，与"不存在"同语义（404）。
                return Err(McpError::BuiltinNotFound(name));
            }
            state
                .stores
                .mcp
                .set_builtin_disabled(workspace_id, &name, builtin.transport, !enabled)
                .await?;
            crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
            let account_switches = state
                .stores
                .mcp_user
                .builtin_enabled(&principal.user_id)
                .await?;
            let tombstones: HashSet<String> = state
                .stores
                .mcp
                .list_builtin_tombstones(workspace_id)
                .await?
                .into_iter()
                .collect();
            let (effective, disabled_scope) =
                effective_builtin_enabled(builtin, &account_switches, &tombstones);
            Ok(Json(ServerView::builtin(
                builtin,
                workspace_id,
                effective,
                disabled_scope,
            )))
        }
        Err(other) => Err(other.into()),
    }
}

/// `POST /api/v1/workspaces/{workspace_id}/mcp/servers/import`
///
/// **整体原子**：先把整批校验完（名字 / transport / 必填字段 / 引用 / 批次内重名），
/// 任何一条非法都返回第一个错误位置且一条都不落库；写入由 store 在一个事务里完成。
pub async fn import_servers(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<ImportBody>,
) -> Result<Response, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let entries = body.into_entries();
    if entries.is_empty() {
        let location = format!("/api/v1/workspaces/{workspace_id}/mcp/servers");
        let config_version = state.stores.mcp.mcp_config_version(workspace_id).await?;
        return Ok(created_response(
            &location,
            Json(import_result::<ServerView>(&[], config_version)),
        ));
    }

    let mut drafts = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let name = entry.name.clone().unwrap_or_default();
        if !valid_server_name(&name) {
            return Err(import_invalid(
                index,
                format!("name 不符合 {SERVER_NAME_PATTERN}"),
            ));
        }
        let draft = entry
            .into_draft(name, None)
            .map_err(|err| import_invalid(index, err.reason()))?;
        drafts.push(draft);
    }

    // 批次内重名会撞主键；提前按"第一个错误位置"报出来。
    let mut seen = HashSet::with_capacity(drafts.len());
    for (index, draft) in drafts.iter().enumerate() {
        if !seen.insert(draft.name.as_str()) {
            return Err(import_invalid(index, "同批次内 name 重复"));
        }
    }

    // 引用校验一次取全量 secret，避免 N 次查询（用户级 vault）。
    let secrets = state
        .stores
        .mcp
        .list_user_secrets(&principal.user_id)
        .await?;
    let existing: HashSet<&str> = secrets.iter().map(|secret| secret.name.as_str()).collect();
    for (index, draft) in drafts.iter().enumerate() {
        if let Some(missing) = draft
            .env_refs
            .iter()
            .chain(draft.header_refs.iter())
            .find(|name| !existing.contains(name.as_str()))
        {
            return Err(import_invalid(
                index,
                format!("引用的 secret 不存在: {missing}"),
            ));
        }
    }

    let created = state
        .stores
        .mcp
        .create_servers(workspace_id, drafts)
        .await?;
    crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
    let config_version = state.stores.mcp.mcp_config_version(workspace_id).await?;
    let views: Vec<ServerView> = created.iter().map(ServerView::of).collect();
    let location = format!("/api/v1/workspaces/{workspace_id}/mcp/servers");
    Ok(created_response(
        &location,
        Json(import_result(&views, config_version)),
    ))
}

/// 导入响应（前端 `McpImportResult`）：`{results, created, secrets_created,
/// config_version}`，不是裸数组。
///
/// 本端点只收结构化 `ServerBody`，不做内联密钥抽取（`secrets_created` 恒空）；
/// 每条成功写入的行映射成一行 `status: "created"` 的 `results`。
/// `config_version` 是写入后的 workspace 配置版本（issue #254）：前端据此
/// 失效 MCP 列表缓存；用户级导入没有单个 workspace 上下文，保持 0。
fn import_result<T: Serialize>(rows: &[T], config_version: u64) -> Value {
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
            let value = serde_json::to_value(row).unwrap_or(Value::Null);
            let name = value.get("name").cloned().unwrap_or(Value::Null);
            json!({
                "name": name,
                "original_name": name,
                "renamed": false,
                "status": "created",
            })
        })
        .collect();
    json!({
        "results": results,
        "created": rows.len(),
        "secrets_created": Vec::<String>::new(),
        "config_version": config_version,
    })
}

/// `POST .../discover` 响应里的一条工具（前端 `McpToolSummary` 的最小子集）。
///
/// 与 `GET .../tools` 的 `ToolView` 分开：那个端点是旧的 `schema/source` 形状，
/// 而 discover 是前端「探测」面板直接消费的 `McpDiscoveryResult`
/// （`input_schema` / `binding_source`；调用点见
/// `apps/web/src/pages/ChatAgent/utils/api/mcp.ts` 的 `discoverWorkspaceMcpServer`）。
#[derive(Debug, Serialize)]
pub struct DiscoverToolView {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub binding: ToolBinding,
    /// 前端词表：`override|preset|group|default|policy`（dsalpha 把第一档叫
    /// `override`，存储层的 `BindingSource::User` 在 wire 上映射成它）。
    pub binding_source: &'static str,
}

/// `POST .../discover` 的响应体：`{server: McpDiscoveryResult}`。
///
/// `status` 用前端的六值词表；backend 只产出 `connected|error|pending`：
/// - `connected`：握手成功，`tools` 是当前快照；
/// - `error`：握手失败（错误已缓存，`tools` 必为空）；
/// - `pending`：stdio 需要沙箱但这次拿不到执行面（工作区没起/部署没有 provider）；
///   不缓存成错误——下一次工作区就绪后应该重试。
#[derive(Debug, Serialize)]
pub struct DiscoverServerView {
    pub server_name: String,
    pub status: &'static str,
    pub tools: Vec<DiscoverToolView>,
    pub error: String,
    /// 这次发现使用的配置指纹（缓存键；前端可据此判断快照是不是当前配置的）。
    pub config_hash: String,
    pub discovered_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DiscoverEnvelope {
    pub server: DiscoverServerView,
}

/// 绑定来源的 wire 词表（前端 `McpBindingSource`）。
const fn binding_source_wire(source: BindingSource) -> &'static str {
    match source {
        BindingSource::User => "override",
        BindingSource::Preset => "preset",
        BindingSource::Group => "group",
        BindingSource::Default => "default",
        BindingSource::Policy => "policy",
    }
}

/// 发现缓存是否还在 TTL 内。时间戳解析失败按"不新鲜"处理（宁可重连一次）。
fn discovery_is_fresh(discovered_at: &str) -> bool {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(discovered_at) else {
        return false;
    };
    let now = chrono::Utc::now();
    let age = now.signed_duration_since(parsed.with_timezone(&chrono::Utc));
    age >= chrono::Duration::zero() && age < crate::mcp_surface::DISCOVERY_CACHE_TTL
}

/// 快照 + 当前绑定设置 → discover 的工具视图。
async fn discover_tools_view(
    state: &AppState,
    key: &McpServerKey,
) -> Result<Vec<DiscoverToolView>, McpError> {
    let snapshot = state.stores.mcp_snapshots.snapshot(key).await?;
    let settings = state.stores.mcp_snapshots.binding_settings(key).await?;
    Ok(snapshot
        .tools
        .iter()
        .map(|tool| {
            let resolved = resolve_tool(&tool.name, &settings, None, classify_tool(&tool.name));
            DiscoverToolView {
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.schema.clone(),
                binding: resolved.binding,
                binding_source: binding_source_wire(resolved.source),
            }
        })
        .collect())
}

/// 发现缓存行 → HTTP 响应。
async fn discover_view(
    state: &AppState,
    key: &McpServerKey,
    cached: roostbot_store::DiscoverySnapshot,
) -> Result<DiscoverServerView, McpError> {
    Ok(DiscoverServerView {
        server_name: key.name().to_owned(),
        status: match cached.status {
            DiscoveryStatus::Ok => "connected",
            DiscoveryStatus::Error => "error",
        },
        tools: discover_tools_view(state, key).await?,
        error: cached.error_message,
        config_hash: cached.fingerprint,
        discovered_at: Some(cached.discovered_at),
    })
}

/// 拿这次发现要用的沙箱执行面；`None` = 这个部署/工作区现在没有执行面。
///
/// stdio 的进程只能在沙箱里起（issue #256）。与 `mcp_overlay::target_for` 同口径：
/// 只拿执行器、不在这里 `create` 机器（那是工作区 start 的事）。拿不到时返回
/// `pending` 而不是 503：显式点「测试连接」时工作区可能只是还没启动。
async fn discovery_sandbox(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Option<crate::mcp_stdio_bridge::SidecarSandbox> {
    let host_root = state.workspace_root_for_id(workspace_id).await;
    if let Some(exec) = state.exec.clone() {
        crate::routes::workspaces::ensure_dir(&host_root).ok()?;
        return Some(crate::mcp_stdio_bridge::SidecarSandbox {
            exec,
            cwd: host_root.to_string_lossy().into_owned(),
        });
    }
    let provider = state.sandbox.clone()?;
    let kind = provider.kind();
    if matches!(
        kind,
        roostbot_ports::SandboxProviderKind::E2b | roostbot_ports::SandboxProviderKind::Ssh
    ) {
        return None;
    }
    if kind == roostbot_ports::SandboxProviderKind::Local {
        crate::routes::workspaces::ensure_dir(&host_root).ok()?;
    }
    let handle = provider.handle_for(&workspace_id.to_string());
    let exec = provider.exec_server(&handle).await.ok()?;
    Some(crate::mcp_stdio_bridge::SidecarSandbox {
        exec,
        cwd: crate::sandbox::default_cwd(kind, &host_root),
    })
}

/// 控制面 probe 一个 remote（http/sse）server 的 `tools/list`。
///
/// `discovery_uses_secrets = true` 才带 vault header：发现阶段的默认姿态是
/// "不带凭据"，避免把密钥发给一个还没被信任的 server（与 dsalpa 的
/// `discovery_uses_secrets` 同一语义）。
async fn discover_remote(
    state: &AppState,
    server: &McpServer,
    credential_user: Option<&str>,
) -> Result<crate::mcp_oauth::DiscoveryListing, crate::mcp_surface::DiscoveryFailure> {
    use crate::mcp_surface::DiscoveryFailure;
    let Some(url) = server
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return Err(DiscoveryFailure {
            kind: roostbot_store::DiscoveryErrorKind::Other,
            message: format!("server {} 没有可拨的 url", server.name),
        });
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    if server.discovery_uses_secrets && !server.header_refs.is_empty() {
        let Some(user) = credential_user else {
            return Err(DiscoveryFailure::credentials(
                "工作区没有凭据身份，不能解析 header_refs",
            ));
        };
        let values = crate::vault::resolve_secret_values(state, user, &server.header_refs)
            .await
            .map_err(|err| DiscoveryFailure::credentials(err.to_string()))?;
        for name in &server.header_refs {
            let Some(value) = values.get(name) else {
                return Err(DiscoveryFailure::credentials(format!(
                    "vault 里没有 {name}"
                )));
            };
            if crate::mcp_direct::is_reserved_header(name) {
                tracing::warn!(server = %server.name, header = %name, "发现用 header 是协议保留头；跳过");
                continue;
            }
            headers.push((name.clone(), value.clone()));
        }
    }
    crate::mcp_oauth::HttpMcpDiscovery::with_timeout(crate::mcp_surface::REMOTE_DISCOVERY_TIMEOUT)
        .discover_with_headers(url, &headers)
        .await
        .map_err(|err| DiscoveryFailure::from_http(&err))
}

/// 沙箱里拉起 stdio server 的 `tools/list`（一次性，用完即停）。
async fn discover_stdio(
    state: &AppState,
    server: &McpServer,
    sandbox: &crate::mcp_stdio_bridge::SidecarSandbox,
    credential_user: Option<&str>,
) -> Result<crate::mcp_stdio_bridge::BridgeDiscovery, crate::mcp_surface::DiscoveryFailure> {
    use crate::mcp_surface::DiscoveryFailure;
    let Some(command) = server
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    else {
        return Err(DiscoveryFailure {
            kind: roostbot_store::DiscoveryErrorKind::MissingDependency,
            message: format!("stdio server {} 缺少 command", server.name),
        });
    };
    let mut env: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    if !server.env_refs.is_empty() {
        let Some(user) = credential_user else {
            return Err(DiscoveryFailure::credentials(
                "工作区没有凭据身份，不能解析 env_refs",
            ));
        };
        let values = crate::vault::resolve_secret_values(state, user, &server.env_refs)
            .await
            .map_err(|err| DiscoveryFailure::credentials(err.to_string()))?;
        for name in &server.env_refs {
            let Some(value) = values.get(name) else {
                return Err(DiscoveryFailure::credentials(format!(
                    "vault 里没有 {name}"
                )));
            };
            env.insert(name.clone(), value.clone());
        }
    }
    crate::mcp_sidecar::discover_in_sandbox(
        sandbox,
        &format!("discover-{}", server.name),
        command,
        &server.args,
        &env,
    )
    .await
}

/// `POST /api/v1/workspaces/{workspace_id}/mcp/servers/{name}/discover`
///
/// 真连一次 `initialize` + `tools/list`（remote 在控制面 probe；stdio 在沙箱里
/// 起），把结果写进工具快照 + 发现缓存（issue #256）。响应形状对齐前端
/// `McpDiscoveryResult`（`{server: {...}}`，status ∈ connected|error|pending）。
///
/// 语义：
/// - 缓存命中（同一配置指纹 + 未过 TTL）直接返回，**不重复握手**；
/// - 发现失败写 `status=error + error_kind`，同一个事务里清掉旧快照，所以
///   `GET .../tools` 不会返回半套工具；
/// - stdio 需要沙箱执行面；拿不到时返回 `pending`（不缓存、不伪造成功）。
pub async fn discover_server(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
) -> Result<Json<DiscoverEnvelope>, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    // 404 优先（继承来的用户级行不在这条路由的作用域里；它们跟随 #286）。
    let server = state.stores.mcp.get_server(workspace_id, &name).await?;
    let key = McpServerKey::workspace(workspace_id, name.clone());
    let fingerprint = crate::mcp_surface::workspace_fingerprint(&server);

    // 发现可能把工作区 owner 的 vault 值发往用户配置的 URL（discovery_uses_secrets），
    // 所以只有 owner 能触发；工作区行不存在时退回调用者自己的 vault（不会碰到别人）。
    // MCP 配置路由本身的历史缺口不在本批次处理，但这条新的解封路径不能扩大它。
    let workspace = state
        .stores
        .workspace
        .get(workspace_id)
        .await
        .ok()
        .flatten();
    if let Some(workspace) = &workspace
        && workspace.owner_id != principal.user_id
    {
        // 与 404 同形：不泄露"这个工作区有/没有这个 server"。
        return Err(McpError::ServerNotFound(name));
    }
    let owner = workspace
        .map(|workspace| workspace.owner_id)
        .or_else(|| Some(principal.user_id.clone()));

    // 缓存命中：同一配置指纹 + TTL 内。失败也缓存（status=error），避免对同一个
    // 坏 server 连续重试握手。
    if let Some(cached) = state.stores.mcp_snapshots.discovery(&key).await?
        && cached.fingerprint == fingerprint
        && discovery_is_fresh(&cached.discovered_at)
    {
        tracing::debug!(server = %name, status = ?cached.status, "MCP 发现缓存命中");
        return Ok(Json(DiscoverEnvelope {
            server: discover_view(&state, &key, cached).await?,
        }));
    }

    let sandbox = if server.transport == McpTransport::Stdio {
        discovery_sandbox(&state, workspace_id).await
    } else {
        None
    };
    if server.transport == McpTransport::Stdio && sandbox.is_none() {
        // 工作区没起 / 部署没有执行面：诚实地说"还没法发现"，不缓存成错误。
        return Ok(Json(DiscoverEnvelope {
            server: DiscoverServerView {
                server_name: name,
                status: "pending",
                tools: Vec::new(),
                error: String::new(),
                config_hash: fingerprint,
                discovered_at: None,
            },
        }));
    }

    // 两条路径的结果形状不同（HTTP 用 `DiscoveryListing`、沙箱桥用
    // `BridgeDiscovery`）；在这里收敛成同一组字段，缓存/响应只有一种形态。
    let outcome: Result<
        (Vec<roostbot_store::SnapshotToolDraft>, String, String),
        crate::mcp_surface::DiscoveryFailure,
    > = match (&server.transport, &sandbox) {
        (McpTransport::Stdio, Some(sandbox)) => {
            discover_stdio(&state, &server, sandbox, owner.as_deref())
                .await
                .map(|listing| (listing.tools, listing.server_name, listing.server_version))
        }
        (McpTransport::Sse | McpTransport::Http, _) => {
            discover_remote(&state, &server, owner.as_deref())
                .await
                .map(|listing| (listing.tools, listing.server_name, listing.server_version))
        }
        _ => Err(crate::mcp_surface::DiscoveryFailure {
            kind: roostbot_store::DiscoveryErrorKind::Other,
            message: "stdio 发现需要沙箱执行面".to_owned(),
        }),
    };

    let record = match outcome {
        Ok((tools, server_name, server_version)) => {
            let (tools, skipped) = crate::mcp_surface::sanitize_discovered_tools(tools);
            if !skipped.is_empty() {
                tracing::warn!(
                    server = %name,
                    skipped = skipped.len(),
                    "发现结果里有形状不合法的工具；已丢弃（不暴露半套）"
                );
            }
            DiscoveryRecord::Ok {
                fingerprint: fingerprint.clone(),
                server_name,
                server_version,
                tools,
            }
        }
        Err(failure) => {
            state.telemetry.mcp_discovery_failure(&name);
            tracing::warn!(
                server = %name,
                kind = failure.kind.as_str(),
                error = %failure.message,
                "MCP 工具发现失败；已缓存错误并清空旧快照"
            );
            DiscoveryRecord::Error {
                fingerprint: fingerprint.clone(),
                kind: failure.kind,
                message: failure.message,
            }
        }
    };
    let cached = state
        .stores
        .mcp_snapshots
        .record_discovery(&key, record)
        .await?;
    // 工具清单变了 → 沙箱里的 wrapper/文档也要收口（best-effort，不阻塞发现结果）。
    crate::mcp_overlay::refresh_best_effort(&state, workspace_id).await;
    Ok(Json(DiscoverEnvelope {
        server: discover_view(&state, &key, cached).await?,
    }))
}

/// `GET /api/v1/workspaces/{workspace_id}/mcp/servers/{name}/tools`
///
/// 只读缓存：可能是空数组；`synced_at == null` 表示还没发现过（沙箱未就绪）。
pub async fn server_tools(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
) -> Result<Json<ToolsView>, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    // 先做 404：快照存储不重复判断 server 是否存在。
    state.stores.mcp.get_server(workspace_id, &name).await?;
    let key = McpServerKey::workspace(workspace_id, name.clone());
    let snapshot = state.stores.mcp_snapshots.snapshot(&key).await?;
    let settings = state.stores.mcp_snapshots.binding_settings(&key).await?;
    Ok(Json(ToolsView {
        server_name: name,
        tools: snapshot_view(&snapshot, &settings),
        order_modes: Vec::new(),
        discovered_at: snapshot.synced_at.clone(),
        synced_at: snapshot.synced_at,
    }))
}

/// `GET /api/v1/mcp/servers`：当前用户全部工作区的汇总。
///
/// 响应形状是 `{servers, max_servers}`（`ChatAgent/utils/api/mcp.ts` 的
/// `CatalogServerList`），不是裸数组：前端 `getMcpCatalog` 读 `data.servers`
/// 与 `data.max_servers`（加号按钮的上限提示）。`max_servers` 取用户级
/// server 上限 [`MAX_USER_SERVERS`]——这个列表上的"新增"走
/// `POST /api/v1/mcp/servers`（用户级，`scope='user'`），工作区级行的
/// 上限另由 `MAX_SERVERS_PER_WORKSPACE` 管。本端点没有其它调用方
/// （2026-11 审计：只有前端与两条契约测试），所以不保留裸数组兼容。
pub async fn list_all_servers(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, McpError> {
    let servers = state
        .stores
        .mcp
        .list_servers_for_user(&principal.user_id)
        .await?;
    let rows: Vec<ServerSummaryView> = servers.iter().map(ServerSummaryView::of).collect();
    Ok(Json(json!({
        "servers": rows,
        "max_servers": MAX_USER_SERVERS,
    })))
}

/// `POST /api/v1/mcp/servers/probe`
///
/// 试连同样需要沙箱（要真的把进程拉起来）；它是旧端点，没有执行面就回 503。
/// 新代码的探测走 `discover`（有缓存与 pending 语义）。
/// `?workspace_id=` 只用于把 id 带进错误体；不传时为 `null`。
pub async fn probe_server(
    State(_state): State<AppState>,
    _principal: Principal,
    Query(query): Query<ProbeQuery>,
) -> Result<Response, McpError> {
    let workspace_id = match query.workspace_id {
        Some(raw) => Some(parse_workspace(&raw)?.to_string()),
        None => None,
    };
    Err(sandbox_not_ready(workspace_id.as_deref()))
}

// ===========================================================================
// 用户级 server（批次 5b）：跨工作区，`scope='user'`，不绑任何工作区。
//
// 密钥安全与工作区级同一条底线：`env_refs` / `header_refs` 只存 secret 名，
// 没有任何响应回显值（`GET .../reveal` **永不做**，也不注册）。
// ===========================================================================

/// 用户级 server 的响应视图：`source` 恒为 `"user"`，比工作区级多 `new_workspaces`。
#[derive(Debug, Clone, Serialize)]
pub struct UserServerView {
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_refs: Vec<String>,
    pub url: Option<String>,
    pub header_refs: Vec<String>,
    pub enabled: bool,
    pub new_workspaces: bool,
    pub tools_count: usize,
    pub tools_synced_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub description: String,
    pub instruction: String,
    pub tool_exposure_mode: String,
    pub placement: String,
    pub discovery_uses_secrets: bool,
    pub config_version: u64,
    pub source: &'static str,
}

impl UserServerView {
    fn of(server: &UserMcpServer) -> Self {
        Self {
            name: server.name.clone(),
            transport: server.transport,
            command: server.command.clone(),
            args: server.args.clone(),
            env_refs: server.env_refs.clone(),
            url: server.url.clone(),
            header_refs: server.header_refs.clone(),
            enabled: server.enabled,
            new_workspaces: server.new_workspaces,
            tools_count: server.tools.len(),
            tools_synced_at: server.tools_synced_at.clone(),
            created_at: server.created_at.clone(),
            updated_at: server.updated_at.clone(),
            description: server.description.clone(),
            instruction: server.instruction.clone(),
            tool_exposure_mode: server.tool_exposure_mode.as_str().to_owned(),
            placement: server.placement.as_str().to_owned(),
            discovery_uses_secrets: server.discovery_uses_secrets,
            config_version: server.version,
            source: "user",
        }
    }
}

/// `PATCH .../new-workspaces`：兼容 `{"enabled": bool}`（dsalpha 前端形状）与
/// `{"new_workspaces": bool}` 两种写法。
#[derive(Debug, Default, Deserialize)]
pub struct NewWorkspacesBody {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub new_workspaces: Option<bool>,
}

impl NewWorkspacesBody {
    fn value(&self) -> Option<bool> {
        self.new_workspaces.or(self.enabled)
    }
}

/// `PATCH .../binding`：只改 vault 引用，`None` = 该组不动。
///
/// "binding" 是"把哪个 secret 名注入这个 server"，落库仍是 `env_refs` /
/// `header_refs` 两列——没有第二份绑定表，也就没有第二份真相。
#[derive(Debug, Default, Deserialize)]
pub struct BindingBody {
    #[serde(default)]
    pub env_refs: Option<Vec<String>>,
    #[serde(default)]
    pub header_refs: Option<Vec<String>>,
}

fn secret_not_found(name: &str) -> McpError {
    McpError::bad_request(json!({ "code": "secret_not_found", "name": name }))
}

/// 该用户 vault 里的 secret 名（去重）。
///
/// 0030 起 vault 是用户级：用户级 server 的引用天然跨工作区，一条查询就够，
/// 不再需要"扫该用户所有工作区"（那是工作区级 vault 时期的将就）。
async fn user_secret_names(state: &AppState, user_id: &str) -> Result<HashSet<String>, McpError> {
    Ok(state
        .stores
        .mcp
        .list_user_secrets(user_id)
        .await?
        .into_iter()
        .map(|secret| secret.name)
        .collect())
}

async fn ensure_user_secret_refs(
    state: &AppState,
    user_id: &str,
    env_refs: &[String],
    header_refs: &[String],
) -> Result<(), McpError> {
    if env_refs.is_empty() && header_refs.is_empty() {
        return Ok(());
    }
    let existing = user_secret_names(state, user_id).await?;
    for name in env_refs.iter().chain(header_refs) {
        if !existing.contains(name) {
            return Err(secret_not_found(name));
        }
    }
    Ok(())
}

/// 引用里在该用户 vault 中**不存在**的 secret 名（去重、保持引用顺序）。
///
/// 与 [`ensure_user_secret_refs`] 的区别：这个不报错，用来在列表行上把"缺什么"
/// 明确告诉前端（`missing_secrets`）。开启路径仍然用 ensure 那条——缺引用时
/// **不写入 enabled**（契约 #254：明确报错，不启动该 server）。
fn missing_secret_refs(
    env_refs: &[String],
    header_refs: &[String],
    existing: &HashSet<String>,
) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for name in env_refs.iter().chain(header_refs) {
        if !existing.contains(name) && !missing.contains(name) {
            missing.push(name.clone());
        }
    }
    missing
}

/// 内置 server 在某个 workspace 的有效开关。
///
/// 解析顺序（契约 #254）：账号级开关（`mcp_builtin_enabled`，缺省 = 开）→
/// workspace tombstone（只减不增）。返回 `(enabled, disabled_scope)`。
/// 部署清单的静态开关由调用方先过滤（[`crate::mcp_surface::BuiltinMcpCatalog::servers`]）。
fn effective_builtin_enabled(
    builtin: &crate::mcp_surface::BuiltinMcpServer,
    account_switches: &std::collections::BTreeMap<String, bool>,
    tombstones: &HashSet<String>,
) -> (bool, Option<&'static str>) {
    let account_enabled = account_switches.get(&builtin.name).copied().unwrap_or(true);
    if !account_enabled {
        return (false, Some("user"));
    }
    if tombstones.contains(&builtin.name) {
        return (false, Some("workspace"));
    }
    (true, None)
}

/// `POST /api/v1/mcp/servers`：建用户级 server（跨工作区）。
pub async fn create_user_server(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<ServerBody>,
) -> Result<Response, McpError> {
    let Some(name) = body.name.clone() else {
        return Err(invalid_server_name(""));
    };
    if !valid_server_name(&name) {
        return Err(invalid_server_name(&name));
    }
    let draft = body
        .into_user_draft(name.clone(), None)
        .map_err(ConfigError::into_mcp_error)?;
    ensure_user_secret_refs(
        &state,
        &principal.user_id,
        &draft.env_refs,
        &draft.header_refs,
    )
    .await?;

    let server = state
        .stores
        .mcp_user
        .create_server(&principal.user_id, draft)
        .await?;
    let location = format!("/api/v1/mcp/servers/{name}");
    Ok(created_response(
        &location,
        Json(UserServerView::of(&server)),
    ))
}

/// `PUT /api/v1/mcp/servers/{name}`
pub async fn update_user_server(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<ServerBody>,
) -> Result<Json<UserServerView>, McpError> {
    if !valid_server_name(&name) {
        return Err(invalid_server_name(&name));
    }
    if let Some(requested) = &body.name
        && requested != &name
    {
        return Err(McpError::bad_request(json!({
            "code": "name_mismatch",
            "name": requested,
            "path_name": name,
        })));
    }
    // 404 优先：先确认这一行存在，再校验配置与引用（与工作区级一致）。
    let before = state
        .stores
        .mcp_user
        .get_server(&principal.user_id, &name)
        .await?;
    let draft = body
        .into_user_draft(name.clone(), Some(before.placement))
        .map_err(ConfigError::into_mcp_error)?;
    ensure_user_secret_refs(
        &state,
        &principal.user_id,
        &draft.env_refs,
        &draft.header_refs,
    )
    .await?;
    let server = state
        .stores
        .mcp_user
        .update_server(&principal.user_id, &name, draft)
        .await?;
    Ok(Json(UserServerView::of(&server)))
}

/// `DELETE /api/v1/mcp/servers/{name}`
pub async fn delete_user_server(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<StatusCode, McpError> {
    state
        .stores
        .mcp_user
        .delete_server(&principal.user_id, &name)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PATCH /api/v1/mcp/servers/{name}/enabled`
pub async fn set_user_server_enabled(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<UserServerView>, McpError> {
    let Some(enabled) = body.enabled else {
        return Err(McpError::bad_request(json!({
            "code": "invalid_enabled",
            "message": "enabled 必须是布尔值",
        })));
    };
    if enabled {
        // 与工作区级同一条规则（契约 #254）：缺 vault 引用 → 明确报错，不启用。
        let current = state
            .stores
            .mcp_user
            .get_server(&principal.user_id, &name)
            .await?;
        ensure_user_secret_refs(
            &state,
            &principal.user_id,
            &current.env_refs,
            &current.header_refs,
        )
        .await?;
    }
    let server = state
        .stores
        .mcp_user
        .set_enabled(&principal.user_id, &name, enabled)
        .await?;
    Ok(Json(UserServerView::of(&server)))
}

/// `PATCH /api/v1/mcp/servers/{name}/binding`
///
/// 只接受 vault 里**已存在**的 secret 名；不存在 → 400 `secret_not_found`
/// （工作区级用的是 `secret_missing`，用户级按本批次契约用这个码）。
pub async fn set_user_server_binding(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<BindingBody>,
) -> Result<Json<UserServerView>, McpError> {
    if !valid_server_name(&name) {
        return Err(invalid_server_name(&name));
    }
    if body.env_refs.is_none() && body.header_refs.is_none() {
        return Err(McpError::bad_request(json!({
            "code": "binding_required",
            "hint": "至少提供 env_refs 或 header_refs",
        })));
    }
    let binding = UserMcpBinding {
        env_refs: body.env_refs,
        header_refs: body.header_refs,
    };
    ensure_user_secret_refs(
        &state,
        &principal.user_id,
        binding.env_refs.as_deref().unwrap_or_default(),
        binding.header_refs.as_deref().unwrap_or_default(),
    )
    .await?;
    let server = state
        .stores
        .mcp_user
        .set_binding(&principal.user_id, &name, binding)
        .await?;
    Ok(Json(UserServerView::of(&server)))
}

/// `PATCH /api/v1/mcp/servers/{name}/new-workspaces`
pub async fn set_user_server_new_workspaces(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<NewWorkspacesBody>,
) -> Result<Json<serde_json::Value>, McpError> {
    let Some(new_workspaces) = body.value() else {
        return Err(McpError::bad_request(json!({
            "code": "invalid_new_workspaces",
            "message": "enabled / new_workspaces 必须是布尔值",
        })));
    };
    let server = state
        .stores
        .mcp_user
        .set_new_workspaces(&principal.user_id, &name, new_workspaces)
        .await?;
    Ok(Json(json!({
        "name": server.name,
        "new_workspaces": server.new_workspaces,
        "enabled_in_new_workspaces": server.new_workspaces,
    })))
}

/// `GET /api/v1/mcp/servers/{name}/tools`：只读缓存，不伪造。
pub async fn user_server_tools(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<ToolsView>, McpError> {
    state
        .stores
        .mcp_user
        .get_server(&principal.user_id, &name)
        .await?;
    let key = McpServerKey::user(principal.user_id, name.clone());
    let snapshot = state.stores.mcp_snapshots.snapshot(&key).await?;
    let settings = state.stores.mcp_snapshots.binding_settings(&key).await?;
    Ok(Json(ToolsView {
        server_name: name,
        tools: snapshot_view(&snapshot, &settings),
        order_modes: Vec::new(),
        discovered_at: snapshot.synced_at.clone(),
        synced_at: snapshot.synced_at,
    }))
}

/// `POST /api/v1/mcp/servers/{name}/discover`：用户级 HTTP/SSE 发现。
///
/// 与工作区级 `discover` 共用同一套缓存与失败语义（配置指纹、失败清空旧快照、
/// `discovery_uses_secrets` 才带 vault header）。stdio 用户行没有单一工作区上下文，
/// 这里不猜一个沙箱：返回 503 `sandbox_not_ready`，让调用方在具体工作区里触发。
pub async fn discover_user_server(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<DiscoverEnvelope>, McpError> {
    let server = state
        .stores
        .mcp_user
        .get_server(&principal.user_id, &name)
        .await?;
    if server.transport == McpTransport::Stdio {
        return Err(McpError::service_unavailable(json!({
            "code": "sandbox_not_ready",
            "server": name,
            "hint": "用户级 stdio server 的发现需要在具体工作区的沙箱里进行",
        })));
    }
    let url = server
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            McpError::bad_request(json!({
                "code": "mcp_server_url_required",
                "server": name,
                "hint": "discover 需要 server 的 HTTP/SSE 地址",
            }))
        })?;
    let key = McpServerKey::user(principal.user_id.clone(), name.clone());
    let fingerprint = crate::mcp_surface::user_fingerprint(&server);

    let mut headers: Vec<(String, String)> = Vec::new();
    if server.discovery_uses_secrets && !server.header_refs.is_empty() {
        let values =
            crate::vault::resolve_secret_values(&state, &principal.user_id, &server.header_refs)
                .await
                .map_err(|err| {
                    McpError::service_unavailable(json!({
                        "code": "mcp_vault_unavailable",
                        "server": name,
                        "message": err.to_string(),
                        "hint": "在 /apps 重新连接 App 以刷新 vault 凭据",
                    }))
                })?;
        for header in &server.header_refs {
            let Some(value) = values.get(header) else {
                return Err(McpError::service_unavailable(json!({
                    "code": "mcp_vault_unavailable",
                    "server": name,
                    "name": header,
                    "hint": "在 /apps 重新连接 App 以刷新 vault 凭据",
                })));
            };
            if crate::mcp_direct::is_reserved_header(header) {
                tracing::warn!(server = %name, header = %header, "发现用 header 是协议保留头；跳过");
                continue;
            }
            headers.push((header.clone(), value.clone()));
        }
    }

    let outcome = crate::mcp_oauth::HttpMcpDiscovery::with_timeout(
        crate::mcp_surface::REMOTE_DISCOVERY_TIMEOUT,
    )
    .discover_with_headers(url, &headers)
    .await;
    let record = match outcome {
        Ok(listing) => {
            let (tools, skipped) = crate::mcp_surface::sanitize_discovered_tools(listing.tools);
            if !skipped.is_empty() {
                tracing::warn!(
                    server = %name,
                    skipped = skipped.len(),
                    "用户级发现结果里有形状不合法的工具；已丢弃"
                );
            }
            DiscoveryRecord::Ok {
                fingerprint,
                server_name: listing.server_name,
                server_version: listing.server_version,
                tools,
            }
        }
        Err(err) => {
            let failure = crate::mcp_surface::DiscoveryFailure::from_http(&err);
            state.telemetry.mcp_discovery_failure(&name);
            tracing::warn!(
                server = %name,
                kind = failure.kind.as_str(),
                error = %failure.message,
                "用户级 MCP 工具发现失败；已缓存错误并清空旧快照"
            );
            DiscoveryRecord::Error {
                fingerprint,
                kind: failure.kind,
                message: failure.message,
            }
        }
    };
    let cached = state
        .stores
        .mcp_snapshots
        .record_discovery(&key, record)
        .await?;
    // 用户级 server 可能被多个工作区继承：逐个 refresh（无执行面时自动跳过）。
    if let Ok(workspaces) = state.stores.workspace.list(&principal.user_id, 100).await {
        for workspace in workspaces {
            crate::mcp_overlay::refresh_best_effort(&state, workspace.id).await;
        }
    }
    Ok(Json(DiscoverEnvelope {
        server: discover_view(&state, &key, cached).await?,
    }))
}

/// `POST /api/v1/mcp/servers/import`：用户级批量导入，**整体原子**。
pub async fn import_user_servers(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<ImportBody>,
) -> Result<Response, McpError> {
    let entries = body.into_entries();
    if entries.is_empty() {
        return Ok(created_response(
            "/api/v1/mcp/servers",
            Json(json!({
                "results": [],
                "created": 0,
                "secrets_created": Vec::<String>::new(),
                "config_version": 0,
            })),
        ));
    }

    let mut drafts = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let name = entry.name.clone().unwrap_or_default();
        if !valid_server_name(&name) {
            return Err(import_invalid(
                index,
                format!("name 不符合 {SERVER_NAME_PATTERN}"),
            ));
        }
        let draft = entry
            .into_user_draft(name, None)
            .map_err(|err| import_invalid(index, err.reason()))?;
        drafts.push(draft);
    }

    let mut seen = HashSet::with_capacity(drafts.len());
    for (index, draft) in drafts.iter().enumerate() {
        if !seen.insert(draft.name.as_str()) {
            return Err(import_invalid(index, "同批次内 name 重复"));
        }
    }

    // 引用校验一次取全量（跨该用户所有工作区的 vault），避免 N 次查询。
    let existing = user_secret_names(&state, &principal.user_id).await?;
    for (index, draft) in drafts.iter().enumerate() {
        if let Some(missing) = draft
            .env_refs
            .iter()
            .chain(draft.header_refs.iter())
            .find(|name| !existing.contains(name.as_str()))
        {
            return Err(import_invalid(
                index,
                format!("引用的 secret 不存在: {missing}"),
            ));
        }
    }

    let created = state
        .stores
        .mcp_user
        .create_servers(&principal.user_id, drafts)
        .await?;
    let views: Vec<UserServerView> = created.iter().map(UserServerView::of).collect();
    // 用户级导入没有单个 workspace 的版本号（它跨工作区）；配置版本按
    // workspace 读，这里是账号面，保持 0（与旧响应同形）。
    Ok(created_response(
        "/api/v1/mcp/servers",
        Json(import_result(&views, 0)),
    ))
}

// ===========================================================================
// 内置目录：清单是部署配置（`builtin_mcp.json`），enabled 是每用户状态。
//
// 券商目录（issue #201）也在这里：注册表编在二进制里（`crate::brokerages`），
// `enabled` 落在用户级 `mcp_servers` 行（第一次 PATCH 时创建，与 `/mcp/servers`
// 同一份真相）；图标按名字生成、可缓存、不要求 Bearer（`<img>` 不会带）。
//
// **仍不做**：`GET /mcp/vault/secrets/{name}/reveal`（密钥永不回显）→ 404。
// ===========================================================================

/// 一条内置服务（名字 / 描述 / transport + 该用户是否启用）。
#[derive(Debug, Clone, Serialize)]
pub struct BuiltinServerView {
    pub name: String,
    pub description: String,
    pub transport: McpTransport,
    pub enabled: bool,
}

/// `GET /api/v1/mcp/builtin-servers` 的响应。
#[derive(Debug, Clone, Serialize)]
pub struct BuiltinServerList {
    pub servers: Vec<BuiltinServerView>,
}

/// `GET /api/v1/mcp/presets`
///
/// 把 `assets/mcp/*.json`（单 server 预设）与编进二进制的迁移包清单统一成
/// `{presets: [...]}`。每行带 `enabled` / `requires` / `disabled_reason`；
/// disabled 的预设**不进工具面**，但必须在这里可见——否则"配置了却没生效"
/// 只能靠翻日志，用户只会看到工具面凭空少东西。
pub async fn list_presets(_principal: Principal) -> Result<Json<Value>, McpError> {
    let views = crate::mcp_presets::list_views().map_err(|reason| {
        McpError::service_unavailable(json!({
            "code": "presets_unavailable",
            "reason": reason,
        }))
    })?;
    Ok(Json(json!({ "presets": views })))
}

/// `GET /api/v1/mcp/builtin-servers`
///
/// 清单不存在 → **200 空列表**（这个部署没有内置服务，不是错误）。
pub async fn list_builtin_servers(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<BuiltinServerList>, McpError> {
    let enabled = state
        .stores
        .mcp_user
        .builtin_enabled(&principal.user_id)
        .await?;
    let servers = state
        .builtin_mcp
        .servers()
        .into_iter()
        .map(|server| BuiltinServerView {
            name: server.name.clone(),
            description: server.description.clone(),
            transport: server.transport,
            // 没有显式行 = 启用（与 dsalpha 的 disable-marker 语义一致）。
            enabled: enabled.get(&server.name).copied().unwrap_or(true),
        })
        .collect();
    Ok(Json(BuiltinServerList { servers }))
}

/// `PATCH /api/v1/mcp/builtin-servers/{name}/enabled`：幂等（upsert）。
pub async fn set_builtin_enabled(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<serde_json::Value>, McpError> {
    if !state.builtin_mcp.contains(&name) {
        return Err(McpError::BuiltinNotFound(name));
    }
    let Some(enabled) = body.enabled else {
        return Err(McpError::bad_request(json!({
            "code": "invalid_enabled",
            "message": "enabled 必须是布尔值",
        })));
    };
    state
        .stores
        .mcp_user
        .set_builtin_enabled(&principal.user_id, &name, enabled)
        .await?;
    Ok(Json(json!({ "name": name, "enabled": enabled })))
}

/// `GET /api/v1/mcp/builtin-servers/{name}/tools`
///
/// 工具清单必须来自执行面（runner 真的连上这个 server）；本批次没有那条链路，
/// 所以**一律 503 `sandbox_not_ready`**，不返回空数组冒充"查过了"。
pub async fn builtin_server_tools(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, McpError> {
    if !state.builtin_mcp.contains(&name) {
        return Err(McpError::BuiltinNotFound(name));
    }
    Err(McpError::service_unavailable(json!({
        "code": "sandbox_not_ready",
        "builtin": name,
        "hint": "内置服务的工具清单要等执行面（批次 5b），控制面不伪造",
    })))
}

/// `POST /api/v1/mcp/servers/{name}/oauth/start` 的响应。
#[derive(Debug, Clone, Serialize)]
pub struct OAuthStartView {
    pub authorize_url: String,
    /// 不透明的一次性 state（本批次没有回调端点，因此不回验；形状先固定下来）。
    pub state: String,
    pub expires_in: u64,
    pub redirect_uri: String,
}

/// `POST /api/v1/mcp/servers/{name}/oauth/start`
///
/// **最小可用**：没有 OAuth 部署配置 → 503 `mcp_oauth_unconfigured`；配置了 →
/// 返回一个待授权的 URL。回调 / token 交换 / 刷新都不在本批次（见契约 §9）：
/// 它们需要三方 OAuth 应用与回调域名，不是代码量问题。
pub async fn start_user_server_oauth(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<OAuthStartView>, McpError> {
    let Some(config) = state.mcp_oauth.as_ref() else {
        return Err(McpError::service_unavailable(json!({
            "code": "mcp_oauth_unconfigured",
            "hint": "部署未配置 ROOSTBOT_MCP_OAUTH_AUTHORIZE_URL / CLIENT_ID / REDIRECT_URI",
        })));
    };
    // 配置好了才轮到资源存在性：没有这一行 → 404（不区分"不存在"与"无权查看"）。
    state
        .stores
        .mcp_user
        .get_server(&principal.user_id, &name)
        .await?;
    let oauth_state = Uuid::now_v7().to_string();
    Ok(Json(OAuthStartView {
        authorize_url: config.authorize_url(&oauth_state),
        state: oauth_state,
        expires_in: MCP_OAUTH_STATE_TTL_SECONDS,
        redirect_uri: config.redirect_uri.clone(),
    }))
}

/// `GET /api/v1/mcp/brokerages` —— 券商 MCP 目录（issue #201）。
///
/// 注册表是编进二进制的 `crate::brokerages::BROKERAGES`；每行额外带 `enabled`
/// ——用户级 `mcp_servers` 行存在时取它的开关，不存在即 `false`。只读，不做
/// 任何上游调用。前端按 `features.brokerages` 决定是否显示入口。
pub async fn list_brokerages(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<serde_json::Value>, McpError> {
    let rows = state
        .stores
        .mcp_user
        .list_servers(&principal.user_id)
        .await?;
    let mut brokerages = Vec::with_capacity(crate::brokerages::BROKERAGES.len());
    for brokerage in crate::brokerages::BROKERAGES {
        let row = rows.iter().find(|row| row.name == brokerage.name);
        let mut value = serde_json::to_value(brokerage)
            .map_err(|err| McpError::Unavailable(err.to_string()))?;
        value["enabled"] = json!(row.is_some_and(|row| row.enabled));
        brokerages.push(value);
    }
    Ok(Json(json!({ "brokerages": brokerages })))
}

/// `PATCH /api/v1/mcp/brokerages/{name}/enabled`
///
/// 幂等：第一次为该用户创建用户级 server 行（地址/transport 来自注册表），
/// 之后只改 `enabled`。竞态由唯一索引兜底——并发首次创建时输家回落到
/// `set_enabled`，不会出现两行。
pub async fn set_brokerage_enabled(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<serde_json::Value>, McpError> {
    let Some(brokerage) = crate::brokerages::find(&name) else {
        return Err(McpError::Api(ApiError::not_found_with(json!({
            "code": "brokerage_not_found",
            "name": name,
        }))));
    };
    let Some(enabled) = body.enabled else {
        return Err(McpError::bad_request(json!({
            "code": "invalid_enabled",
            "message": "enabled 必须是布尔值",
        })));
    };
    let server = match state
        .stores
        .mcp_user
        .get_server(&principal.user_id, &name)
        .await
    {
        Ok(_server) => {
            state
                .stores
                .mcp_user
                .set_enabled(&principal.user_id, &name, enabled)
                .await?
        }
        Err(McpStoreError::ServerNotFound(_)) => {
            let draft = UserMcpServerDraft {
                name: brokerage.name.to_owned(),
                transport: McpTransport::Http,
                command: None,
                args: Vec::new(),
                env_refs: Vec::new(),
                url: Some(brokerage.url.to_owned()),
                header_refs: Vec::new(),
                enabled,
                new_workspaces: false,
                description: String::new(),
                instruction: String::new(),
                tool_exposure_mode: McpToolExposureMode::Summary,
                placement: McpPlacement::Host,
                discovery_uses_secrets: false,
            };
            match state
                .stores
                .mcp_user
                .create_server(&principal.user_id, draft)
                .await
            {
                Ok(server) => server,
                // 另一个 PATCH 抢先建了行：幂等地改成这次请求的开关。
                Err(McpStoreError::ServerExists(_)) => {
                    state
                        .stores
                        .mcp_user
                        .set_enabled(&principal.user_id, &name, enabled)
                        .await?
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) => return Err(err.into()),
    };
    Ok(Json(json!({
        "name": server.name,
        "enabled": server.enabled,
        "transport": server.transport,
        "url": server.url,
        "command": server.command,
        "args": server.args,
        "env_refs": server.env_refs,
        "header_refs": server.header_refs,
        "env": {},
        "headers": {},
        "description": brokerage.description,
        "instruction": "",
        "tool_exposure_mode": "all",
        "oauth_status": null,
        "new_workspaces": server.new_workspaces,
        "tools_count": server.tools.len(),
        "tools_synced_at": server.tools_synced_at,
        "created_at": server.created_at,
        "updated_at": server.updated_at,
        "source": "brokerage",
    })))
}

/// `GET /api/v1/mcp/brokerages/{name}/icon`
///
/// 由名字生成的 SVG 字母标，公开可缓存。`<img src>` 不会带 `Authorization`，
/// 所以**不要求 Bearer**；不存在的券商 404。
pub async fn brokerage_icon(AxumPath(name): AxumPath<String>) -> Result<Response, ApiError> {
    let Some(svg) = crate::brokerages::icon_svg(&name) else {
        return Err(ApiError::not_found_with(json!({
            "code": "brokerage_not_found",
            "name": name,
        })));
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/svg+xml")
        .header(header::CACHE_CONTROL, "public, max-age=86400, immutable")
        .header(header::ETAG, format!("\"brokerage-{name}-v1\""))
        .body(axum::body::Body::from(svg))
        .map_err(|err| ApiError::Internal(format!("构造券商图标响应失败: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Principal;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_store::{BindingPreset, SnapshotToolDraft};
    use serde_json::json;
    use tower::ServiceExt;

    fn test_settings() -> roostbot_core::Settings {
        roostbot_core::Settings {
            env: roostbot_core::Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join("roostbot-mcp-t1-tests"),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn test_state() -> AppState {
        AppState::builder(test_settings(), None).build()
    }

    fn workspace_server(name: &str) -> McpServerDraft {
        McpServerDraft {
            name: name.to_owned(),
            transport: McpTransport::Http,
            command: None,
            args: Vec::new(),
            env_refs: Vec::new(),
            url: Some("https://example.com/mcp".to_owned()),
            header_refs: Vec::new(),
            enabled: true,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary,
            placement: McpPlacement::Host,
            discovery_uses_secrets: false,
            source_plugin: None,
        }
    }

    fn user_server(name: &str) -> UserMcpServerDraft {
        UserMcpServerDraft {
            name: name.to_owned(),
            transport: McpTransport::Http,
            command: None,
            args: Vec::new(),
            env_refs: Vec::new(),
            url: Some("https://example.com/mcp".to_owned()),
            header_refs: Vec::new(),
            enabled: true,
            new_workspaces: true,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary,
            placement: McpPlacement::Host,
            discovery_uses_secrets: false,
        }
    }

    #[tokio::test]
    async fn workspace_tools_report_current_binding_and_source() {
        let state = test_state();
        let workspace_id = WorkspaceId::now();
        state
            .stores
            .mcp
            .create_server(workspace_id, workspace_server("github"))
            .await
            .expect("建 server");
        let key = McpServerKey::workspace(workspace_id, "github");
        let mut settings = BindingSettings::new();
        settings.preset = Some(BindingPreset::PtcOnly);
        settings.set_override("Write-File", ToolBinding::Direct);
        state
            .stores
            .mcp_snapshots
            .set_binding_settings(&key, settings)
            .await
            .expect("写绑定设置");
        state
            .stores
            .mcp_snapshots
            .replace_snapshot(
                &key,
                vec![
                    SnapshotToolDraft::new("read_file", "读文件", json!({"type": "object"})),
                    SnapshotToolDraft::new("Write-File", "写文件", json!({"type": "object"})),
                ],
                "2026-11-27T00:00:00.000Z",
            )
            .await
            .expect("写快照");

        let response = server_tools(
            State(state),
            Principal::new("alice"),
            AxumPath((workspace_id.to_string(), "github".to_owned())),
        )
        .await
        .expect("tools 端点")
        .0;

        assert_eq!(
            response.synced_at.as_deref(),
            Some("2026-11-27T00:00:00.000Z")
        );
        assert_eq!(response.tools.len(), 2);
        // 快照按折叠名排序：read_file < write-file。
        let read = &response.tools[0];
        assert_eq!(read.name, "read_file");
        assert_eq!(read.folded_name, "read_file");
        assert_eq!(read.binding, ToolBinding::Ptc);
        assert_eq!(read.source, BindingSource::Preset);
        assert_eq!(read.schema, json!({"type": "object"}));

        let write = &response.tools[1];
        assert_eq!(write.name, "Write-File");
        assert_eq!(write.folded_name, "write-file");
        assert_eq!(write.binding, ToolBinding::Direct);
        assert_eq!(write.source, BindingSource::User);
    }

    #[tokio::test]
    async fn workspace_without_snapshot_returns_empty_and_null_synced_at() {
        let state = test_state();
        let workspace_id = WorkspaceId::now();
        state
            .stores
            .mcp
            .create_server(workspace_id, workspace_server("never-synced"))
            .await
            .expect("建 server");

        let response = server_tools(
            State(state),
            Principal::new("alice"),
            AxumPath((workspace_id.to_string(), "never-synced".to_owned())),
        )
        .await
        .expect("server 存在就该 200")
        .0;

        assert!(response.tools.is_empty());
        assert_eq!(response.synced_at, None, "从未同步必须能区分于同步了零工具");
    }

    #[tokio::test]
    async fn unknown_workspace_server_is_still_404() {
        let state = test_state();
        let workspace_id = WorkspaceId::now();
        let result = server_tools(
            State(state),
            Principal::new("alice"),
            AxumPath((workspace_id.to_string(), "missing".to_owned())),
        )
        .await;
        assert!(result.is_err(), "没有这一行必须 404，不能返回空数组");
    }

    #[tokio::test]
    async fn user_tools_use_the_same_snapshot_and_resolver() {
        let state = test_state();
        state
            .stores
            .mcp_user
            .create_server("alice", user_server("personal"))
            .await
            .expect("建用户级 server");
        let key = McpServerKey::user("alice", "personal");
        let mut settings = BindingSettings::new();
        settings.set_override("search", ToolBinding::Both);
        state
            .stores
            .mcp_snapshots
            .set_binding_settings(&key, settings)
            .await
            .expect("写绑定设置");
        state
            .stores
            .mcp_snapshots
            .replace_snapshot(
                &key,
                vec![
                    SnapshotToolDraft::new("search", "搜索", json!({})),
                    SnapshotToolDraft::new("fetch", "抓取", json!({})),
                ],
                "2026-11-27T00:00:00.000Z",
            )
            .await
            .expect("写快照");

        let response = user_server_tools(
            State(state),
            Principal::new("alice"),
            AxumPath("personal".to_owned()),
        )
        .await
        .expect("用户级 tools 端点")
        .0;

        assert_eq!(response.tools.len(), 2);
        let fetch = response.tools.iter().find(|t| t.name == "fetch").unwrap();
        let search = response.tools.iter().find(|t| t.name == "search").unwrap();
        assert_eq!(fetch.binding, ToolBinding::Ptc);
        assert_eq!(fetch.source, BindingSource::Default);
        assert_eq!(search.binding, ToolBinding::Both);
        assert_eq!(search.source, BindingSource::User);
    }

    #[tokio::test]
    async fn tools_view_shares_the_folded_name_rule() {
        // 下划线与连字符是不同工具：快照里两条都要在，不能被折叠合并。
        let snapshot = ToolSnapshot {
            tools: vec![
                roostbot_store::SnapshotTool {
                    name: "get_stock_data".to_owned(),
                    folded_name: "get_stock_data".to_owned(),
                    description: String::new(),
                    schema: json!({}),
                    binding: ToolBinding::Ptc,
                    read_only: false,
                },
                roostbot_store::SnapshotTool {
                    name: "get-stock-data".to_owned(),
                    folded_name: "get-stock-data".to_owned(),
                    description: String::new(),
                    schema: json!({}),
                    binding: ToolBinding::Ptc,
                    read_only: false,
                },
            ],
            synced_at: Some("2026-11-27T00:00:00.000Z".to_owned()),
        };
        let views = snapshot_view(&snapshot, &BindingSettings::new());
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].folded_name, "get_stock_data");
        assert_eq!(views[1].folded_name, "get-stock-data");
        assert_ne!(views[0].folded_name, views[1].folded_name);
    }

    // ---------------------------------------------------------- /mcp/brokerages

    /// 目录是编进二进制的注册表；新用户没有任何行，全部 `enabled=false`。
    #[tokio::test]
    async fn brokerages_route_lists_the_shipped_registry() {
        let app = crate::router::router(test_state());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mcp/brokerages")
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        let rows = json["brokerages"].as_array().expect("brokerages 数组");
        assert!(!rows.is_empty());
        assert!(rows.iter().any(|row| row["name"] == "moomoo"));
        assert!(rows.iter().all(|row| row["enabled"] == false));
    }

    /// 未授权 → 401（目录是账号级配置面）。
    #[tokio::test]
    async fn brokerages_route_rejects_a_request_without_a_bearer() {
        let app = crate::router::router(test_state());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mcp/brokerages")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// 开关幂等落库：第一次创建用户级行，第二次只改开关；目录随之回显。
    #[tokio::test]
    async fn brokerage_toggle_creates_then_persists_the_user_row() {
        let state = test_state();
        let app = crate::router::router(state);
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/mcp/brokerages/robinhood/enabled")
                        .header("authorization", "Bearer alice")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"enabled":true}"#))
                        .unwrap(),
                )
                .await
                .expect("请求");
            assert_eq!(response.status(), StatusCode::OK);
            let body = response
                .into_body()
                .collect()
                .await
                .expect("读体")
                .to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
            assert_eq!(json["name"], "robinhood");
            assert_eq!(json["enabled"], true);
            assert_eq!(json["transport"], "http");
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mcp/brokerages")
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        let row = json["brokerages"]
            .as_array()
            .expect("brokerages 数组")
            .iter()
            .find(|row| row["name"] == "robinhood")
            .expect("robinhood");
        assert_eq!(row["enabled"], true);
    }

    /// 未知券商 → 404（不假造成功）。
    #[tokio::test]
    async fn brokerage_toggle_rejects_an_unknown_name() {
        let app = crate::router::router(test_state());
        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/mcp/brokerages/not-a-broker/enabled")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"enabled":true}"#))
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

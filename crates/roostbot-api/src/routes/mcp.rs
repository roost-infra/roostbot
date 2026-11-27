//! MCP 工作区级配置（批次 5a，契约 `docs/contracts/mcp.md`）。
//!
//! 本模块只做**配置面**：CRUD、启停、批量导入、读工具缓存。
//! MCP server 真正跑在用户沙箱里（ADR 0011），控制面不 spawn 进程，因此：
//! - `discover` / `probe` 一律 **503 `sandbox_not_ready`**——沙箱没就绪时**不伪造**工具清单；
//! - `GET .../tools` 只回缓存（可能是空数组）+ `synced_at`。
//!
//! 5a 的已知限制：本分支还没有 `workspaces` 存储（批次 1），所以这里只解析
//! `workspace_id`、**不校验归属**；批次 1 合并后在入口接 `workspace_for`。
//! 跨工作区汇总的归属过滤在 `McpStore::list_servers_for_user` 里（Postgres 实现）。
//!
//! 密钥安全：`env_refs` / `header_refs` 只含 secret 名；写入走
//! [`crate::secrets::SecretBox`]，响应与 `Debug` 里都不会出现明文。

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use roostbot_store::{McpServer, McpServerDraft, McpTransport, revokes_approval_rules};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Principal;
use crate::error::mcp::McpError;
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
        }
    }
}

/// `GET /api/v1/mcp/servers` 的跨工作区汇总行。
#[derive(Debug, Clone, Serialize)]
pub struct ServerSummaryView {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub transport: McpTransport,
    pub enabled: bool,
    pub tools_count: usize,
}

impl ServerSummaryView {
    fn of(server: &McpServer) -> Self {
        Self {
            workspace_id: server.workspace_id,
            name: server.name.clone(),
            transport: server.transport,
            enabled: server.enabled,
            tools_count: server.tools.len(),
        }
    }
}

/// `GET .../{name}/tools`：缓存 + 同步时间（`null` 表示从未发现过）。
#[derive(Debug, Serialize)]
pub struct ToolsView {
    pub tools: Vec<roostbot_store::McpTool>,
    pub synced_at: Option<String>,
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
}

impl ConfigError {
    const fn code(&self) -> &'static str {
        match self {
            Self::InvalidTransport(_) => "invalid_transport",
            Self::CommandRequired => "command_required",
            Self::UrlRequired(_) => "url_required",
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
        };
        McpError::bad_request(detail)
    }
}

impl ServerBody {
    /// 校验 transport / command / url 并转成写入用的 draft。
    fn into_draft(self, name: String) -> Result<McpServerDraft, ConfigError> {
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
        Ok(McpServerDraft {
            name,
            transport,
            command,
            args: self.args,
            env_refs: self.env_refs,
            url,
            header_refs: self.header_refs,
            enabled: self.enabled,
            // 路由只写用户自己配的 server；插件 fan-out 的 provenance 只在安装路径写。
            source_plugin: None,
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

fn valid_server_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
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
async fn ensure_secret_refs(
    state: &AppState,
    workspace_id: WorkspaceId,
    env_refs: &[String],
    header_refs: &[String],
) -> Result<(), McpError> {
    if env_refs.is_empty() && header_refs.is_empty() {
        return Ok(());
    }
    let secrets = state.stores.mcp.list_secrets(workspace_id).await?;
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
    _principal: Principal,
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
        .into_draft(name.clone())
        .map_err(ConfigError::into_mcp_error)?;
    ensure_secret_refs(&state, workspace_id, &draft.env_refs, &draft.header_refs).await?;

    let server = state.stores.mcp.create_server(workspace_id, draft).await?;
    let location = format!("/api/v1/workspaces/{workspace_id}/mcp/servers/{name}");
    Ok(created_response(&location, Json(ServerView::of(&server))))
}

/// `GET /api/v1/workspaces/{workspace_id}/mcp/servers`
pub async fn list_workspace_servers(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Vec<ServerView>>, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let servers = state.stores.mcp.list_servers(workspace_id).await?;
    Ok(Json(servers.iter().map(ServerView::of).collect()))
}

/// `PUT /api/v1/workspaces/{workspace_id}/mcp/servers/{name}`
pub async fn update_server(
    State(state): State<AppState>,
    _principal: Principal,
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
        .into_draft(name.clone())
        .map_err(ConfigError::into_mcp_error)?;
    ensure_secret_refs(&state, workspace_id, &draft.env_refs, &draft.header_refs).await?;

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
    Ok(StatusCode::NO_CONTENT)
}

/// `PATCH /api/v1/workspaces/{workspace_id}/mcp/servers/{name}/enabled`
pub async fn set_server_enabled(
    State(state): State<AppState>,
    _principal: Principal,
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
    let server = state
        .stores
        .mcp
        .set_enabled(workspace_id, &name, enabled)
        .await?;
    Ok(Json(ServerView::of(&server)))
}

/// `POST /api/v1/workspaces/{workspace_id}/mcp/servers/import`
///
/// **整体原子**：先把整批校验完（名字 / transport / 必填字段 / 引用 / 批次内重名），
/// 任何一条非法都返回第一个错误位置且一条都不落库；写入由 store 在一个事务里完成。
pub async fn import_servers(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<ImportBody>,
) -> Result<Response, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let entries = body.into_entries();
    if entries.is_empty() {
        let location = format!("/api/v1/workspaces/{workspace_id}/mcp/servers");
        return Ok(created_response(&location, Json(Vec::<ServerView>::new())));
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
            .into_draft(name)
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

    // 引用校验一次取全量 secret，避免 N 次查询。
    let secrets = state.stores.mcp.list_secrets(workspace_id).await?;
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
    let views: Vec<ServerView> = created.iter().map(ServerView::of).collect();
    let location = format!("/api/v1/workspaces/{workspace_id}/mcp/servers");
    Ok(created_response(&location, Json(views)))
}

/// `POST /api/v1/workspaces/{workspace_id}/mcp/servers/{name}/discover`
///
/// 沙箱未就绪 → 503 `sandbox_not_ready`。**绝不返回伪造的工具清单**：
/// 上层据此判断 "MCP 还没能用"，而不是拿到一个看起来成功的空发现。
pub async fn discover_server(
    State(_state): State<AppState>,
    _principal: Principal,
    AxumPath((workspace_id, _name)): AxumPath<(String, String)>,
) -> Result<Response, McpError> {
    let workspace_id = parse_workspace(&workspace_id)?;
    let raw = workspace_id.to_string();
    Err(sandbox_not_ready(Some(&raw)))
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
    let server = state.stores.mcp.get_server(workspace_id, &name).await?;
    Ok(Json(ToolsView {
        tools: server.tools,
        synced_at: server.tools_synced_at,
    }))
}

/// `GET /api/v1/mcp/servers`：当前用户全部工作区的汇总。
pub async fn list_all_servers(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Vec<ServerSummaryView>>, McpError> {
    let servers = state
        .stores
        .mcp
        .list_servers_for_user(&principal.user_id)
        .await?;
    Ok(Json(servers.iter().map(ServerSummaryView::of).collect()))
}

/// `POST /api/v1/mcp/servers/probe`
///
/// 试连同样需要沙箱（要真的把进程拉起来），所以与 discover 一样回 503。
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

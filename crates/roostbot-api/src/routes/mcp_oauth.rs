//! MCP 第三方 OAuth 的 HTTP 面（契约 6 条里新增的 5 条）。
//!
//! ```text
//! POST   /api/v1/mcp/oauth/start-pending                 发起一次授权（state + PKCE 落库）
//! POST   /api/v1/mcp/oauth/start-pending/upload          上传自定义 OAuth 客户端配置后发起
//! GET    /api/v1/mcp/oauth/callback                      授权服务器回跳：单次认领 state、换 token
//! POST   /api/v1/mcp/servers/{name}/oauth/refresh-schemas 重新拉 tools 快照并刷新 overlay
//! DELETE /api/v1/mcp/servers/{name}/oauth                解绑：删 token 引用 + 清快照
//! ```
//!
//! # 错误码（前端据此区分"去登录"与"配置错"）
//!
//! - `oauth_not_configured`：这个 server 还没有可用的 OAuth 客户端配置 / 连接（重新上传或去连接）；
//! - `oauth_state_invalid`：callback 的 state 未知 / 过期 / 已用过（重新发起授权）；
//! - `oauth_exchange_failed`：token 端点拒绝或不可达（配置错或授权被撤销）；
//! - `mcp_server_not_found`：server 不存在**或不属于当前用户**（不泄露存在性）。
//!
//! # 密钥
//!
//! token 与 client secret 只以 `SecretBox` 密文进 `mcp_servers.provider_config`；
//! 本模块的所有响应视图都**没有**这个字段，日志只记录 server 名 / 错误码。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::routing::{delete, get, post};
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_store::{
    BindingSettings, McpServerKey, McpStoreError, PendingOAuthState, UserMcpServer,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::mcp::McpError;
use crate::mcp_oauth::{
    OAUTH_STATE_TTL_SECONDS, OAuthExchangeError, OAuthProviderConfig, build_authorize_url,
    code_challenge, exchange_code, random_token, read_oauth, refresh_token, write_oauth,
};
use crate::mcp_surface::McpOAuthConfig;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::POST, "/api/v1/mcp/oauth/start-pending", || {
        post(start_pending)
    }),
    route(
        Method::POST,
        "/api/v1/mcp/oauth/start-pending/upload",
        || post(start_pending_upload),
    ),
    route(Method::GET, "/api/v1/mcp/oauth/callback", || {
        get(oauth_callback)
    }),
    route(
        Method::POST,
        "/api/v1/mcp/servers/{name}/oauth/refresh-schemas",
        || post(refresh_schemas),
    ),
    route(Method::DELETE, "/api/v1/mcp/servers/{name}/oauth", || {
        delete(disconnect)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

// ------------------------------------------------------------------- 错误

fn not_configured(server: &str) -> McpError {
    McpError::Api(ApiError::bad_request_with(json!({
        "code": "oauth_not_configured",
        "server": server,
        "hint": "这个 server 还没有 OAuth 客户端配置：上传自定义客户端配置，或让部署配置 ROOSTBOT_MCP_OAUTH_*",
    })))
}

fn not_connected(server: &str) -> McpError {
    McpError::Api(ApiError::not_found_with(json!({
        "code": "oauth_not_configured",
        "server": server,
        "hint": "这个 server 当前没有 OAuth 连接：先完成一次授权",
    })))
}

fn server_not_found(name: &str) -> McpError {
    // 归属错误与不存在同形：404 + 同一个码，不泄露"别人的 server 存在"。
    McpError::Api(ApiError::not_found_with(json!({
        "code": "mcp_server_not_found",
        "name": name,
    })))
}

fn state_invalid() -> McpError {
    McpError::Api(ApiError::bad_request_with(json!({
        "code": "oauth_state_invalid",
        "hint": "state 未知 / 已过期 / 已使用；请重新发起授权",
    })))
}

fn exchange_failed(error: OAuthExchangeError) -> McpError {
    // 只回稳定的 reason，不回上游响应体（AS 可能回显 client_id / token）。
    McpError::Api(ApiError::bad_request_with(json!({
        "code": error.code(),
        "reason": error.reason(),
    })))
}

fn client_invalid(message: &str) -> McpError {
    McpError::Api(ApiError::bad_request_with(json!({
        "code": "oauth_client_invalid",
        "message": message,
    })))
}

fn store_error(name: &str, err: McpStoreError) -> McpError {
    match err {
        McpStoreError::ServerNotFound(_) => server_not_found(name),
        other => McpError::from(other),
    }
}

// ------------------------------------------------------------------- 请求体

/// `start-pending` 的请求体。
///
/// 同时接受两种 server 指认方式，前端两种页面都在用：
/// - `{"name": "github", ...}`（`server_edit` 形状）；
/// - `{"kind": "server", "server": {"name": "github"}, ...}`。
///
/// 另外允许把客户端配置直接带上（`authorization_endpoint` / `client_id` / …）：
/// 已经上传过或用部署配置的调用方可以省略；带了就**按请求里的用**，不落库。
#[derive(Default, Deserialize)]
pub struct StartPendingBody {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub server: Option<ServerRef>,
    #[serde(default)]
    pub return_to: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    /// 页面画这一行时的地址；本版本只接受、不参与判定（保留给后续"行被改过"的检查）。
    #[serde(default)]
    pub expected_url: Option<String>,
    /// 授权时要的 scope 列表（本版本不裁剪，原样进授权 URL）。
    #[serde(default)]
    pub granted_capabilities: Option<Vec<String>>,

    // 内联客户端配置（可选）。
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

/// `{"server": {"name": ...}}` 的宽松形状：也接受裸字符串。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ServerRef {
    Name(String),
    Object { name: String },
}

impl ServerRef {
    fn name(&self) -> &str {
        match self {
            Self::Name(name) | Self::Object { name } => name,
        }
    }
}

/// `start-pending/upload` 的请求体：用户自己的 OAuth 客户端配置。
#[derive(Deserialize)]
pub struct UploadClientBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub server: Option<ServerRef>,
    #[serde(default)]
    pub kind: Option<String>,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub client_id: String,
    /// 可选（公共客户端没有 secret）。**只以密文落库**。
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub return_to: Option<String>,
}

impl UploadClientBody {
    fn server_name(&self) -> Option<&str> {
        self.name
            .as_deref()
            .or_else(|| self.server.as_ref().map(ServerRef::name))
    }
}

/// `GET /mcp/oauth/callback` 的 query。授权服务器按 `application/x-www-form-urlencoded` 回跳。
#[derive(Default, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

// ------------------------------------------------------------- 客户端解析

/// 一次授权要用的客户端配置（可能来自上传、内联或部署环境）。
struct ResolvedClient {
    authorization_endpoint: String,
    token_endpoint: Option<String>,
    client_id: String,
    /// 明文只活在这个函数与 token 请求之间。
    client_secret: Option<String>,
    scope: Option<String>,
    redirect_uri: Option<String>,
}

fn open_secret(state: &AppState, sealed: &str) -> Result<String, McpError> {
    state.secrets.open(sealed.as_bytes()).map_err(|err| {
        tracing::error!(error = %err, "OAuth 密文解封失败（vault 密钥可能换了）");
        McpError::Api(ApiError::bad_request_with(json!({
            "code": "oauth_not_configured",
            "hint": "已保存的 OAuth 凭据无法解开，请重新上传客户端配置并连接",
        })))
    })
}

fn non_empty(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(str::to_owned)
}

fn from_oauth(state: &AppState, oauth: &OAuthProviderConfig) -> Result<ResolvedClient, McpError> {
    let authorization_endpoint = non_empty(&oauth.authorization_endpoint)
        .ok_or_else(|| client_invalid("缺少 authorization_endpoint"))?;
    let client_id = non_empty(&oauth.client_id).ok_or_else(|| client_invalid("缺少 client_id"))?;
    let client_secret = match non_empty(&oauth.client_secret) {
        Some(sealed) => Some(open_secret(state, &sealed)?),
        None => None,
    };
    Ok(ResolvedClient {
        authorization_endpoint,
        token_endpoint: non_empty(&oauth.token_endpoint),
        client_id,
        client_secret,
        scope: non_empty(&oauth.scope),
        redirect_uri: non_empty(&oauth.redirect_uri),
    })
}

fn from_deployment(config: &McpOAuthConfig) -> ResolvedClient {
    ResolvedClient {
        authorization_endpoint: config.authorize_url.clone(),
        token_endpoint: config.token_url.clone(),
        client_id: config.client_id.clone(),
        client_secret: config.client_secret.clone(),
        scope: config.scope.clone(),
        redirect_uri: Some(config.redirect_uri.clone()),
    }
}

fn valid_endpoint(raw: &str) -> bool {
    reqwest::Url::parse(raw).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty())
    })
}

/// 解析一次授权要用的客户端：内联 > 已上传 > 部署配置。
fn resolve_client(
    state: &AppState,
    server_name: &str,
    oauth: Option<&OAuthProviderConfig>,
    body: &StartPendingBody,
) -> Result<ResolvedClient, McpError> {
    if let Some(endpoint) = non_empty(&body.authorization_endpoint) {
        let client_id = non_empty(&body.client_id)
            .ok_or_else(|| client_invalid("带 authorization_endpoint 时必须同时给 client_id"))?;
        if !valid_endpoint(&endpoint) {
            return Err(client_invalid(
                "authorization_endpoint 必须是 http(s) 绝对地址",
            ));
        }
        if let Some(token_endpoint) = non_empty(&body.token_endpoint)
            && !valid_endpoint(&token_endpoint)
        {
            return Err(client_invalid("token_endpoint 必须是 http(s) 绝对地址"));
        }
        return Ok(ResolvedClient {
            authorization_endpoint: endpoint,
            token_endpoint: non_empty(&body.token_endpoint),
            client_id,
            client_secret: non_empty(&body.client_secret),
            scope: non_empty(&body.scope),
            redirect_uri: non_empty(&body.redirect_uri),
        });
    }
    if let Some(oauth) = oauth.filter(|oauth| oauth.can_authorize()) {
        return from_oauth(state, oauth);
    }
    if let Some(config) = &state.mcp_oauth {
        return Ok(from_deployment(config));
    }
    Err(not_configured(server_name))
}

// ------------------------------------------------------------------- 响应

/// `start-pending` / `start-pending/upload` 的响应。**没有 token，也没有 client secret。**
#[derive(Debug, serde::Serialize)]
pub struct StartedOAuthView {
    pub authorize_url: String,
    /// 一次性 CSRF state（已经含在 `authorize_url` 里，不是秘密）。
    pub state: String,
    pub redirect_uri: String,
    pub expires_in: u64,
    pub server: String,
    pub kind: String,
}

/// `SecretBox::seal` 的唯一边界：返回可入库的 `v1:` 字符串（明文立刻丢弃）。
fn seal_secret(state: &AppState, plaintext: &str) -> Result<String, McpError> {
    let sealed = state.secrets.seal(plaintext).map_err(|err| {
        tracing::error!(error = %err, "OAuth 凭据加密失败");
        McpError::Unavailable("OAuth 凭据无法安全保存".to_owned())
    })?;
    String::from_utf8(sealed)
        .map_err(|_| McpError::Unavailable("OAuth 凭据无法安全保存".to_owned()))
}

/// 发起一次授权：生成 state + PKCE、落库、返回授权 URL。
async fn begin_flow(
    state: &AppState,
    user_id: &str,
    server_name: &str,
    kind: &str,
    return_to: Option<String>,
    redirect_override: Option<String>,
    client: ResolvedClient,
) -> Result<StartedOAuthView, McpError> {
    let redirect_uri = redirect_override
        .filter(|raw| !raw.trim().is_empty())
        .or(client.redirect_uri.clone())
        .ok_or_else(|| not_configured(server_name))?;
    let oauth_state = random_token();
    let verifier = random_token();
    let authorize_url = build_authorize_url(
        &client.authorization_endpoint,
        &client.client_id,
        &redirect_uri,
        &oauth_state,
        client.scope.as_deref(),
        &code_challenge(&verifier),
    );
    let now = Utc::now();
    let pending = PendingOAuthState {
        state: oauth_state.clone(),
        user_id: user_id.to_owned(),
        server_name: server_name.to_owned(),
        redirect_uri: redirect_uri.clone(),
        return_to,
        code_verifier: verifier,
        created_at: now.to_rfc3339_opts(SecondsFormat::Millis, true),
        expires_at: (now + chrono::Duration::seconds(OAUTH_STATE_TTL_SECONDS as i64))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    state
        .stores
        .mcp_user
        .create_pending_oauth(pending)
        .await
        .map_err(|err| store_error(server_name, err))?;
    tracing::info!(%user_id, server = %server_name, "MCP OAuth 授权已发起");
    Ok(StartedOAuthView {
        authorize_url,
        state: oauth_state,
        redirect_uri,
        expires_in: OAUTH_STATE_TTL_SECONDS,
        server: server_name.to_owned(),
        kind: kind.to_owned(),
    })
}

fn server_name_from(body: &StartPendingBody) -> Option<&str> {
    body.name
        .as_deref()
        .or_else(|| body.server.as_ref().map(ServerRef::name))
}

async fn load_server(
    state: &AppState,
    user_id: &str,
    name: &str,
) -> Result<UserMcpServer, McpError> {
    state
        .stores
        .mcp_user
        .get_server(user_id, name)
        .await
        .map_err(|err| store_error(name, err))
}

// ------------------------------------------------------------ start-pending

/// `POST /api/v1/mcp/oauth/start-pending`
pub async fn start_pending(
    State(state): State<AppState>,
    principal: Principal,
    body: Option<Json<StartPendingBody>>,
) -> Result<Json<StartedOAuthView>, McpError> {
    let body = body.map_or_else(StartPendingBody::default, |Json(body)| body);
    let name = server_name_from(&body)
        .ok_or_else(|| client_invalid("缺少 server 名（name 或 server.name）"))?
        .to_owned();
    let server = load_server(&state, &principal.user_id, &name).await?;
    let oauth = read_oauth(&server.provider_config);
    let client = resolve_client(&state, &name, oauth.as_ref(), &body)?;
    begin_flow(
        &state,
        &principal.user_id,
        &name,
        body.kind.as_deref().unwrap_or("server"),
        body.return_to,
        body.redirect_uri,
        client,
    )
    .await
    .map(Json)
}

// ------------------------------------------------------- start-pending/upload

/// `POST /api/v1/mcp/oauth/start-pending/upload`
///
/// 前端上传**用户自己的 OAuth 客户端配置**（client_id / secret / 授权端点），
/// 校验后落库（secret 加密），随后立刻发起这次授权。响应与 `start-pending` 同形。
pub async fn start_pending_upload(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<UploadClientBody>,
) -> Result<Json<StartedOAuthView>, McpError> {
    let name = body
        .server_name()
        .ok_or_else(|| client_invalid("缺少 server 名（name 或 server.name）"))?
        .to_owned();
    let server = load_server(&state, &principal.user_id, &name).await?;

    if !valid_endpoint(&body.authorization_endpoint) {
        return Err(client_invalid(
            "authorization_endpoint 必须是 http(s) 绝对地址",
        ));
    }
    if !valid_endpoint(&body.token_endpoint) {
        return Err(client_invalid("token_endpoint 必须是 http(s) 绝对地址"));
    }
    if body.client_id.trim().is_empty() {
        return Err(client_invalid("client_id 不能为空"));
    }

    // 只覆盖客户端字段，token 字段（如果之前连过）原样保留。
    let mut oauth = read_oauth(&server.provider_config).unwrap_or_default();
    oauth.authorization_endpoint = Some(body.authorization_endpoint.clone());
    oauth.token_endpoint = Some(body.token_endpoint.clone());
    oauth.client_id = Some(body.client_id.clone());
    if let Some(secret) = non_empty(&body.client_secret) {
        let sealed = state.secrets.seal(&secret).map_err(|err| {
            tracing::error!(error = %err, "OAuth client_secret 加密失败");
            McpError::Unavailable("OAuth 客户端配置无法安全保存".to_owned())
        })?;
        oauth.client_secret = Some(
            String::from_utf8(sealed)
                .map_err(|_| McpError::Unavailable("OAuth 客户端配置无法安全保存".to_owned()))?,
        );
    }
    if let Some(scope) = non_empty(&body.scope) {
        oauth.scope = Some(scope);
    }
    if let Some(redirect_uri) = non_empty(&body.redirect_uri) {
        oauth.redirect_uri = Some(redirect_uri);
    }
    let provider_config = write_oauth(&server.provider_config, &oauth);
    state
        .stores
        .mcp_user
        .set_provider_config(&principal.user_id, &name, provider_config)
        .await
        .map_err(|err| store_error(&name, err))?;

    let client = from_oauth(&state, &oauth)?;
    begin_flow(
        &state,
        &principal.user_id,
        &name,
        body.kind.as_deref().unwrap_or("server"),
        body.return_to,
        body.redirect_uri,
        client,
    )
    .await
    .map(Json)
}

// ---------------------------------------------------------------- callback

/// `GET /api/v1/mcp/oauth/callback`
///
/// **不带 Bearer**：这是授权服务器把用户浏览器送回本服务的跳转（跨站、跨进程），
/// 身份完全来自 phase 1 铸的、单次使用的 `state`。
pub async fn oauth_callback(
    State(state): State<AppState>,
    Query(query): Query<CallbackQuery>,
) -> Result<Json<Value>, McpError> {
    let oauth_state = query
        .state
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(state_invalid)?;
    // 单次认领：过期 / 未知 / 已用都在这里变成 None，对外同一句
    // `oauth_state_invalid`（不泄露是哪一种）。
    let Some(pending) = state
        .stores
        .mcp_user
        .claim_pending_oauth(oauth_state)
        .await
        .map_err(McpError::from)?
    else {
        return Err(state_invalid());
    };

    // 供应商明确拒绝（用户点了取消 / 拒绝授权）：不换 token，也不回显 description
    // （它可能带内部标识）。
    if query.error.is_some() {
        return Err(exchange_failed(OAuthExchangeError::Rejected(400)));
    }
    let code = query
        .code
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| exchange_failed(OAuthExchangeError::Invalid))?;

    let server = load_server(&state, &pending.user_id, &pending.server_name).await?;
    let mut oauth = read_oauth(&server.provider_config).unwrap_or_default();
    let client = match resolve_client_from_store(&state, &pending.server_name, &oauth) {
        Ok(client) => client,
        Err(err) => {
            let _ = state
                .stores
                .mcp_user
                .delete_pending_oauth(oauth_state)
                .await;
            return Err(err);
        }
    };
    let Some(token_endpoint) = client.token_endpoint.as_deref() else {
        let _ = state
            .stores
            .mcp_user
            .delete_pending_oauth(oauth_state)
            .await;
        return Err(McpError::Api(ApiError::bad_request_with(json!({
            "code": "oauth_not_configured",
            "server": pending.server_name,
            "hint": "客户端配置没有 token_endpoint，无法完成授权码交换",
        }))));
    };

    let bundle = match exchange_code(
        token_endpoint,
        &client.client_id,
        client.client_secret.as_deref(),
        &pending.redirect_uri,
        code,
        &pending.code_verifier,
    )
    .await
    {
        Ok(bundle) => bundle,
        Err(err) => {
            tracing::warn!(
                server = %pending.server_name,
                error = ?err,
                "MCP OAuth token 交换失败"
            );
            let _ = state
                .stores
                .mcp_user
                .delete_pending_oauth(oauth_state)
                .await;
            return Err(exchange_failed(err));
        }
    };

    // 只有密文进库；`bundle` 在函数结束时丢弃。
    oauth.authorization_endpoint = Some(client.authorization_endpoint.clone());
    oauth.token_endpoint = Some(token_endpoint.to_owned());
    oauth.client_id = Some(client.client_id.clone());
    // 部署级机密客户端：这次连接之后 refresh 还要用它，所以也存密文（只存一次）。
    if oauth.client_secret.is_none()
        && let Some(secret) = client.client_secret.as_deref()
    {
        oauth.client_secret = Some(seal_secret(&state, secret)?);
    }
    oauth.access_token = Some(seal_secret(&state, &bundle.access_token)?);
    if let Some(refresh_token) = bundle.refresh_token.as_deref() {
        oauth.refresh_token = Some(seal_secret(&state, refresh_token)?);
    }
    oauth.token_type = Some(bundle.token_type.clone());
    oauth.scope = bundle.scope.clone().or_else(|| client.scope.clone());
    oauth.connected_at = Some(now_rfc3339());
    oauth.expires_at = bundle.expires_in.map(expiry_rfc3339);
    let provider_config = write_oauth(&server.provider_config, &oauth);
    state
        .stores
        .mcp_user
        .set_provider_config(&pending.user_id, &pending.server_name, provider_config)
        .await
        .map_err(|err| store_error(&pending.server_name, err))?;

    tracing::info!(
        user_id = %pending.user_id,
        server = %pending.server_name,
        "MCP OAuth 连接完成"
    );
    Ok(Json(json!({
        "ok": true,
        "server": pending.server_name,
        // 只回状态与过期时间；token 明文/密文都不出现。
        "status": "connected",
        "expires_at": oauth.expires_at,
        "scope": oauth.scope,
    })))
}

/// 回调时重新解析客户端（优先已上传配置，其次部署配置）。
fn resolve_client_from_store(
    state: &AppState,
    server_name: &str,
    oauth: &OAuthProviderConfig,
) -> Result<ResolvedClient, McpError> {
    if oauth.can_authorize() {
        return from_oauth(state, oauth);
    }
    if let Some(config) = &state.mcp_oauth {
        return Ok(from_deployment(config));
    }
    Err(not_configured(server_name))
}

// ------------------------------------------------------------ refresh-schemas

/// `POST /api/v1/mcp/servers/{name}/oauth/refresh-schemas`
///
/// 用已连接的 access token 重新 `tools/list`，把快照整批换掉，并触发 overlay 重装。
/// 返回刷新后的工具数（前端直接用这个数更新行）。
pub async fn refresh_schemas(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, McpError> {
    let server = load_server(&state, &principal.user_id, &name).await?;
    let mut oauth = read_oauth(&server.provider_config).ok_or_else(|| not_connected(&name))?;
    let sealed_access = oauth
        .access_token
        .clone()
        .ok_or_else(|| not_connected(&name))?;
    let mut access_token = open_secret(&state, &sealed_access)?;
    let client = resolve_client_from_store(&state, &name, &oauth)?;

    // token 过期且上游给了 refresh token：先续期（失败就是配置/授权问题，给稳定码）。
    if token_expired(oauth.expires_at.as_deref()) {
        let (Some(token_endpoint), Some(sealed_refresh)) = (
            client.token_endpoint.as_deref(),
            oauth.refresh_token.clone(),
        ) else {
            return Err(McpError::Api(ApiError::conflict_with(json!({
                "code": "oauth_exchange_failed",
                "reason": "access token 已过期且没有 refresh token，请重新授权",
            }))));
        };
        let refresh = open_secret(&state, &sealed_refresh)?;
        let bundle = refresh_token(
            token_endpoint,
            &client.client_id,
            client.client_secret.as_deref(),
            &refresh,
        )
        .await
        .map_err(exchange_failed)?;
        access_token.clone_from(&bundle.access_token);
        oauth.access_token = Some(seal_secret(&state, &bundle.access_token)?);
        if let Some(new_refresh) = bundle.refresh_token.as_deref() {
            oauth.refresh_token = Some(seal_secret(&state, new_refresh)?);
        }
        oauth.token_type = Some(bundle.token_type);
        oauth.expires_at = bundle.expires_in.map(expiry_rfc3339);
        let provider_config = write_oauth(&server.provider_config, &oauth);
        state
            .stores
            .mcp_user
            .set_provider_config(&principal.user_id, &name, provider_config)
            .await
            .map_err(|err| store_error(&name, err))?;
    }

    let url = server
        .url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| {
            McpError::Api(ApiError::bad_request_with(json!({
                "code": "mcp_server_url_required",
                "server": name,
                "hint": "refresh-schemas 需要 server 的 HTTP/SSE 地址",
            })))
        })?;
    let tools = state
        .mcp_discovery
        .discover(url, &access_token)
        .await
        .map_err(|err| {
            tracing::warn!(server = %name, error = %err, "MCP 工具发现失败");
            // 用户显式刷新工具清单失败：`mcp_discovery_failures_total{server}`。
            // 这是可重试的配置/网络问题，和"服务不可用"分开计数。
            state.telemetry.mcp_discovery_failure(&name);
            McpError::service_unavailable(json!({
                "code": "mcp_discovery_failed",
                "server": name,
                "message": err.to_string(),
            }))
        })?;
    let discovered_at = now_rfc3339();
    let key = McpServerKey::user(principal.user_id.clone(), name.clone());
    let tool_count = tools.len();
    state
        .stores
        .mcp_snapshots
        .replace_snapshot(&key, tools, &discovered_at)
        .await
        .map_err(|err| store_error(&name, err))?;

    // overlay：用户级 server 会进入每个继承它的工作区，逐个触发（没有执行面时
    // `install_workspace_tools` 自己返回 Skipped，不报错）。
    refresh_overlays(&state, &principal.user_id).await;

    Ok(Json(json!({
        "server_name": name,
        "status": "ok",
        "error": "",
        "tool_count": tool_count,
        "discovered_at": discovered_at,
    })))
}

async fn refresh_overlays(state: &AppState, user_id: &str) {
    let workspaces = match state.stores.workspace.list(user_id, 100).await {
        Ok(workspaces) => workspaces,
        Err(err) => {
            tracing::debug!(error = %err, "refresh-schemas 读工作区失败，跳过 overlay");
            return;
        }
    };
    for workspace in workspaces {
        // best-effort：overlay 没装好不该让"刷新工具清单"失败；下一次回合开始前
        // 还会再触发一次（`mcp_overlay` 的第三个触发点）。
        crate::mcp_overlay::refresh_best_effort(state, workspace.id).await;
    }
}

/// 解密后的 token 是否已过期（留 30 秒余量）。
fn token_expired(expires_at: Option<&str>) -> bool {
    expires_at
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some_and(|at| at.with_timezone(&Utc) <= Utc::now() + chrono::Duration::seconds(30))
}

fn expiry_rfc3339(seconds: u64) -> String {
    (Utc::now() + chrono::Duration::seconds(seconds as i64))
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

// ------------------------------------------------------------------ disconnect

/// `DELETE /api/v1/mcp/servers/{name}/oauth`
///
/// 解绑：清掉 token（access / refresh / 过期时间），**保留**上传的客户端配置
/// （下次连接不用重传）与 server 行本身；同时清掉这个 server 的工具快照与绑定策略。
pub async fn disconnect(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, McpError> {
    let server = load_server(&state, &principal.user_id, &name).await?;
    let Some(mut oauth) = read_oauth(&server.provider_config) else {
        return Err(not_connected(&name));
    };
    if !oauth.is_connected() {
        return Err(not_connected(&name));
    }

    oauth.access_token = None;
    oauth.refresh_token = None;
    oauth.token_type = None;
    oauth.expires_at = None;
    oauth.connected_at = None;
    let provider_config = write_oauth(&server.provider_config, &oauth);
    state
        .stores
        .mcp_user
        .set_provider_config(&principal.user_id, &name, provider_config)
        .await
        .map_err(|err| store_error(&name, err))?;

    // 关联快照策略：快照清空（不是删 server 行），绑定设置回到默认。
    let key = McpServerKey::user(principal.user_id.clone(), name.clone());
    state
        .stores
        .mcp_snapshots
        .replace_snapshot(&key, Vec::new(), &now_rfc3339())
        .await
        .map_err(|err| store_error(&name, err))?;
    state
        .stores
        .mcp_snapshots
        .set_binding_settings(&key, BindingSettings::new())
        .await
        .map_err(|err| store_error(&name, err))?;

    tracing::info!(user_id = %principal.user_id, server = %name, "MCP OAuth 已解绑");
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests;

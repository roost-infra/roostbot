//! 连接应用：`/api/v1/connected-apps/*`（Composio 风格的上游 + 沙箱 HTTP MCP）。
//!
//! - 部署配置 `ROOSTBOT_CONNECTED_APPS_BASE_URL` / `_SECRET` / `_MCP_URL`；用户也可以
//!   `PUT /key` 存自己的 project key（**vault 用户级密文 + 指纹**，永不回显）；
//! - 未配置 base URL → 所有路由 503 `integration_unconfigured`；
//!   base URL 在但一把 key 都没有 → `GET` 回 `configured: false`（诚实空目录，
//!   不是假成功），连接操作仍 503；
//! - 上游的 app 目录是权威；账号列表**以本地 `integration_accounts` 为准**
//!   （删除一条后列表立刻少一条，不依赖上游缓存刷新），但连接动作必须上游
//!   成功才落本地行。
//!
//! # app connector 也是 MCP server（issue #286）
//!
//! 连接成功后把 Composio 的 **hosted HTTP MCP 端点**注册成一条用户级
//! `mcp_servers` 行（`scope='user'`、`name='composio'`）：
//!
//! ```text
//! transport=http, placement=sandbox, new_workspaces=true
//! header_refs=["x-api-key"]          // secret 名与 header 名同形（本仓库契约）
//! discovery_uses_secrets=true
//! ```
//!
//! 值只进 vault：直接模式写 `x-api-key=<project key>`；托管模式（上游返回
//! `managed_mcp_url` + `connector_token`）写 `Authorization=Bearer <proxy token>`，
//! Composio 的 project key 不落沙箱。控制面只做一次 `tools/list` 发现并写快照，
//! **不装配 host-side callTool**——工具调用发生在沙箱（`placement=sandbox`）。
//! 断连最后一个账号时删除该行与对应 vault secret，工具立即从工具面消失。
//!
//! 凭据只以 `ciphertext` 存在；响应里的 account 只有 `{id, alias, status}`，
//! connector 视图只有 `secret_refs` 与工具名，不含任何值。

use axum::http::Method;
use roostbot_store::{
    DiscoveryRecord, McpServerKey, McpStoreError, McpTransport, NewIntegrationAccount,
    UserMcpServer, UserMcpServerDraft,
};
use serde_json::{Value, json};

use crate::error::integration::IntegrationError;
use crate::integrations::{UpstreamRequest, call, require_configured, upstream_url};
use crate::market::encode_segment;
use crate::state::AppState;

/// 连接账号行（一个上游 account 一行）。
pub const PROVIDER: &str = "connected-apps";

/// 注册给沙箱的 MCP server 名（dsalpha 同款：普通 server，不是第二套传输）。
pub const CONNECTOR_SERVER_NAME: &str = "composio";

/// 直接模式的 header / vault secret 名。本仓库的契约是 `header_refs` 里的名字
/// 同时作为 HTTP header 名（`overlay` 生成 `${vault:NAME}`），所以这里用 header 名。
pub const CONNECTOR_DIRECT_SECRET: &str = "x-api-key";

/// 托管模式的 header / vault secret 名：值形如 `Bearer <proxy token>`。
pub const CONNECTOR_MANAGED_SECRET: &str = "Authorization";

/// 进 prompt 的 connector 说明（Composio 工具是沙箱执行）。
const CONNECTOR_DESCRIPTION: &str =
    "Connected apps (Gmail, GitHub, Slack, Notion, ...) exposed by Composio Tool Router.";

/// 缺连接时的可执行提示：模型/面板都能照着做。
const CONNECTOR_INSTRUCTION: &str = "Composio executes connected-app tools from the workspace \
    sandbox. If a tool reports that an app is not connected, ask the user to connect it at /apps \
    (POST /api/v1/connected-apps/{slug}/connect) and retry.";

/// 上游响应里的托管 MCP 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedConnector {
    url: String,
    token: String,
}

#[derive(serde::Deserialize)]
pub struct PutKeyBody {
    #[serde(alias = "key")]
    pub api_key: String,
}

/// 手写 `Debug`：project key 是凭据，不能进日志。
impl std::fmt::Debug for PutKeyBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PutKeyBody")
            .field("api_key", &"<redacted>")
            .finish()
    }
}

fn deployment_key(state: &AppState) -> Option<&str> {
    state.settings.integrations.connected_apps.secret.as_deref()
}

fn deployment_mcp_url(state: &AppState) -> Option<String> {
    state.settings.integrations.connected_apps.mcp_url.clone()
}

/// 读用户自己保存的 project key（vault 里的密文 → 明文只在本函数作用域）。
async fn user_key(state: &AppState, user_id: &str) -> Result<Option<String>, IntegrationError> {
    let snapshot = state.stores.mcp.user_vault_snapshot(user_id).await?;
    let Some(ciphertext) = snapshot.ciphertexts.get(CONNECTOR_DIRECT_SECRET) else {
        return Ok(None);
    };
    Ok(Some(state.secrets.open(ciphertext)?))
}

/// 用户 key 优先，部署 key 兜底。
async fn active_key(state: &AppState, user_id: &str) -> Result<Option<String>, IntegrationError> {
    if let Some(key) = user_key(state, user_id).await? {
        return Ok(Some(key));
    }
    Ok(deployment_key(state).map(str::to_owned))
}

/// 写 / 覆盖一个用户级 vault secret。值只在请求作用域内存在，落库前已经 `seal`。
async fn put_user_secret(
    state: &AppState,
    user_id: &str,
    name: &str,
    value: &str,
    description: &str,
) -> Result<(), IntegrationError> {
    state.stores.user.get_or_create(user_id).await?;
    let ciphertext = state.secrets.seal(value)?;
    let fingerprint = state.secrets.fingerprint(value);
    match state
        .stores
        .mcp
        .create_user_secret(user_id, name, ciphertext, fingerprint, description)
        .await
    {
        Ok(_) => Ok(()),
        Err(McpStoreError::SecretExists(_)) => {
            let ciphertext = state.secrets.seal(value)?;
            let fingerprint = state.secrets.fingerprint(value);
            state
                .stores
                .mcp
                .update_user_secret(user_id, name, ciphertext, fingerprint)
                .await?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// 删除一个用户级 vault secret；不存在不算失败（断连是幂等的）。
async fn delete_user_secret_quiet(
    state: &AppState,
    user_id: &str,
    name: &str,
) -> Result<(), IntegrationError> {
    match state.stores.mcp.delete_user_secret(user_id, name).await {
        Ok(()) | Err(McpStoreError::SecretNotFound(_)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn body_string(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// 上游 connect 响应里的 Tool Router MCP URL。
///
/// 兼容三种写法：顶层 `mcp_url`、`mcp.url`、`tool_router.url`。没有就退回部署
/// 配置 `ROOSTBOT_CONNECTED_APPS_MCP_URL`；再没有就注册一个 `base_url/mcp`
/// 占位行（**不做发现**，避免对未声明的端点发凭据）。
fn mcp_url_from_body(body: &Value) -> Option<String> {
    body_string(body, "mcp_url")
        .or_else(|| body.get("mcp").and_then(|mcp| body_string(mcp, "url")))
        .or_else(|| {
            body.get("tool_router")
                .and_then(|router| body_string(router, "url"))
        })
}

/// 上游响应里的托管 proxy 配置（`managed_mcp_url` + `connector_token`）。
///
/// 托管模式的意义：沙箱只拿到 proxy token，Composio 的 project key 留在控制面。
/// 支持顶层字段、`mcp.*` 与 `managed.*` 三种写法。
fn managed_from_body(body: &Value) -> Option<ManagedConnector> {
    let nested = |key: &str| {
        body.get("mcp")
            .and_then(|mcp| body_string(mcp, key))
            .or_else(|| {
                body.get("managed")
                    .and_then(|managed| body_string(managed, key))
            })
    };
    let url = body_string(body, "managed_mcp_url").or_else(|| nested("managed_url"))?;
    let token = body_string(body, "connector_token").or_else(|| nested("connector_token"))?;
    Some(ManagedConnector { url, token })
}

fn bearer_value(token: &str) -> String {
    if token.to_ascii_lowercase().starts_with("bearer ") {
        token.to_owned()
    } else {
        format!("Bearer {token}")
    }
}

/// `GET /api/v1/connected-apps`（也是 PUT/DELETE key 的响应形状）。
pub async fn list(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let user_key = user_key(state, user_id).await?;
    let key = match &user_key {
        Some(key) => Some(key.clone()),
        None => deployment_key(state).map(str::to_owned),
    };
    let using_deployment_key = user_key.is_none() && key.is_some();
    let connector = connector_view(state, user_id).await?;
    let Some(key) = key else {
        // base URL 有、key 没有：如实回 configured=false，让面板去引导填 key。
        return Ok(json!({
            "configured": false,
            "using_deployment_key": using_deployment_key,
            "apps": [],
            "connector": connector,
            "error": Value::Null,
        }));
    };

    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::GET,
            url: upstream_url(base, "/connected-apps"),
            body: None,
            secret: Some(&key),
            client_id: settings.client_id.as_deref(),
            idempotent: true,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝读取应用目录", &response));
    }

    let apps = response
        .body
        .get("apps")
        .cloned()
        .or_else(|| response.body.as_array().cloned().map(Value::Array))
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let accounts = state.stores.integrations.list(user_id, PROVIDER).await?;

    let apps: Vec<Value> = apps
        .iter()
        .filter_map(|app| {
            let slug = app.get("slug").and_then(Value::as_str)?;
            let mut accounts: Vec<Value> = accounts
                .iter()
                .filter(|account| account.meta.get("slug").and_then(Value::as_str) == Some(slug))
                .map(|account| {
                    json!({
                        "id": account.account_ref,
                        "alias": account.meta.get("alias").cloned().unwrap_or(Value::Null),
                        "status": account.status,
                    })
                })
                .collect();
            // 账号多时稳定排序：上游顺序不可控，按 id 排便于前端 diff。
            accounts.sort_by(|left, right| {
                left["id"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(right["id"].as_str().unwrap_or_default())
            });
            Some(json!({
                "slug": slug,
                "name": app.get("name").cloned().unwrap_or(Value::Null),
                "description": app.get("description").cloned().unwrap_or(Value::Null),
                "logo": app.get("logo").cloned().unwrap_or(Value::Null),
                "categories": app.get("categories").cloned().unwrap_or_else(|| json!([])),
                "connected": !accounts.is_empty(),
                "accounts": accounts,
            }))
        })
        .collect();

    Ok(json!({
        "configured": true,
        "using_deployment_key": using_deployment_key,
        "apps": apps,
        "connector": connector,
        "error": Value::Null,
    }))
}

/// `POST /api/v1/connected-apps/{slug}/connect` → `{url, connector}`。
pub async fn connect(
    state: &AppState,
    user_id: &str,
    slug: &str,
    alias: Option<&str>,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let key = active_key(state, user_id)
        .await?
        .ok_or(IntegrationError::Unconfigured { provider: PROVIDER })?;
    let using_deployment_key = user_key(state, user_id).await?.is_none();
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::POST,
            url: upstream_url(
                base,
                &format!("/connected-apps/{}/connect", encode_segment(slug)),
            ),
            body: Some(json!({ "alias": alias })),
            secret: Some(&key),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝创建连接", &response));
    }
    let url = response
        .body
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| IntegrationError::UpstreamInvalid {
            provider: PROVIDER,
            message: "上游没有返回授权链接".to_owned(),
        })?;

    // 上游先给了 account id 时落一行 pending：GET 立刻能看到"已发起"，
    // 真正的 connected 状态由上游后续事件/查询推进（本批没有回调路由）。
    if let Some(account_id) = response
        .body
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        state.stores.user.get_or_create(user_id).await?;
        let ciphertext = state.secrets.seal(account_id)?;
        let fingerprint = state.secrets.fingerprint(account_id);
        state
            .stores
            .integrations
            .upsert(NewIntegrationAccount {
                user_id: user_id.to_owned(),
                provider: PROVIDER.to_owned(),
                account_ref: account_id.to_owned(),
                ciphertext,
                fingerprint,
                status: "pending".to_owned(),
                meta: json!({ "slug": slug, "alias": alias }),
                expires_at: None,
            })
            .await?;
    }

    // MCP 注册是连接流程的一部分，但**失败不回滚 OAuth**：授权链接已经有效，
    // 用户至少能完成连接；错误放在 `connector.error` 里，下一次 connect 会重试。
    let connector =
        register_connector(state, user_id, &response.body, &key, using_deployment_key).await;
    Ok(json!({ "url": url, "connector": connector }))
}

/// 把本次连接使用的 MCP 端点、header 与工具清单接成一条用户级 server 行。
async fn register_connector(
    state: &AppState,
    user_id: &str,
    body: &Value,
    key: &str,
    using_deployment_key: bool,
) -> Value {
    match register_connector_inner(state, user_id, body, key, using_deployment_key).await {
        Ok(view) => view,
        Err(err) => {
            tracing::warn!(error = %err.detail_json(), "连接器 MCP 注册失败；OAuth 连接仍保留");
            json!({
                "registered": false,
                "server": CONNECTOR_SERVER_NAME,
                "error": err.detail_json(),
            })
        }
    }
}

async fn register_connector_inner(
    state: &AppState,
    user_id: &str,
    body: &Value,
    key: &str,
    using_deployment_key: bool,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    state.stores.user.get_or_create(user_id).await?;

    let response_mcp_url = mcp_url_from_body(body);
    let explicit_url = response_mcp_url
        .clone()
        .or_else(|| deployment_mcp_url(state));
    let managed = managed_from_body(body);

    // 端点：托管模式用 proxy 地址；直接模式用响应/部署配置；两者都没有时登记
    // `base_url/mcp` 占位（不做发现，避免把 key 发给未声明的端点）。
    let (url, secret_name, secret_value, mode) = match managed {
        Some(managed) => (
            managed.url,
            CONNECTOR_MANAGED_SECRET,
            bearer_value(&managed.token),
            "managed",
        ),
        None => (
            explicit_url
                .clone()
                .unwrap_or_else(|| format!("{base}/mcp")),
            CONNECTOR_DIRECT_SECRET,
            key.to_owned(),
            "direct",
        ),
    };

    let description = if mode == "managed" {
        "Composio Tool Router proxy token (managed by this deployment)."
    } else {
        "Composio project key (user-scoped vault secret)."
    };
    put_user_secret(state, user_id, secret_name, &secret_value, description).await?;

    let draft = UserMcpServerDraft {
        name: CONNECTOR_SERVER_NAME.to_owned(),
        transport: McpTransport::Http,
        command: None,
        args: Vec::new(),
        env_refs: Vec::new(),
        url: Some(url),
        header_refs: vec![secret_name.to_owned()],
        enabled: true,
        // 兼容现有工作区：注册后立刻进入每个 workspace 的 MCP 配置。
        new_workspaces: true,
        placement: crate::mcp_surface::default_placement(McpTransport::Http, true),
        discovery_uses_secrets: true,
        description: CONNECTOR_DESCRIPTION.to_owned(),
        instruction: CONNECTOR_INSTRUCTION.to_owned(),
        tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
    };
    let server = match state
        .stores
        .mcp_user
        .get_server(user_id, CONNECTOR_SERVER_NAME)
        .await
    {
        Ok(_) => {
            state
                .stores
                .mcp_user
                .update_server(user_id, CONNECTOR_SERVER_NAME, draft)
                .await?
        }
        Err(McpStoreError::ServerNotFound(_)) => {
            state.stores.mcp_user.create_server(user_id, draft).await?
        }
        Err(err) => return Err(err.into()),
    };

    // 只有上游/部署明确给了 MCP 端点才去握手；占位 URL 不冒领凭据。
    let (discovery_error, tool_count) = if explicit_url.is_some() || mode == "managed" {
        discover_connector(state, user_id, &server, &secret_value).await
    } else {
        (
            Some("上游没有返回 MCP 端点；已登记 base_url/mcp 占位，不会向它发送凭据".to_owned()),
            0,
        )
    };

    Ok(json!({
        "registered": true,
        "server": server.name,
        "transport": server.transport.as_str(),
        "placement": server.placement.as_str(),
        "mode": mode,
        "secret_refs": server.header_refs,
        "tool_count": tool_count,
        "discovery_error": discovery_error,
        "using_deployment_key": using_deployment_key,
    }))
}

/// 控制面 probe 一次 HTTP MCP `tools/list`（发现/缓存），调用仍发生在沙箱。
///
/// 返回 `(错误消息, 工具数)`；错误会写进发现缓存并清空旧快照（不暴露半套工具）。
async fn discover_connector(
    state: &AppState,
    user_id: &str,
    server: &UserMcpServer,
    header_value: &str,
) -> (Option<String>, usize) {
    let Some(url) = server
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return (Some("connector 没有可拨的 MCP URL".to_owned()), 0);
    };
    let Some(header) = server.header_refs.first() else {
        return (Some("connector 没有 vault header 引用".to_owned()), 0);
    };
    let key = McpServerKey::user(user_id.to_owned(), server.name.clone());
    let fingerprint = crate::mcp_surface::user_fingerprint(server);
    let listing = crate::mcp_oauth::HttpMcpDiscovery::with_timeout(
        crate::mcp_surface::REMOTE_DISCOVERY_TIMEOUT,
    )
    .discover_with_headers(url, &[(header.clone(), header_value.to_owned())])
    .await;

    let result = match listing {
        Ok(listing) => {
            let (tools, skipped) = crate::mcp_surface::sanitize_discovered_tools(listing.tools);
            if !skipped.is_empty() {
                tracing::warn!(
                    server = %server.name,
                    skipped = skipped.len(),
                    "连接器发现结果里有形状不合法的工具；已丢弃"
                );
            }
            state
                .stores
                .mcp_snapshots
                .record_discovery(
                    &key,
                    DiscoveryRecord::Ok {
                        fingerprint,
                        server_name: listing.server_name,
                        server_version: listing.server_version,
                        tools,
                    },
                )
                .await
                .map(|snapshot| {
                    let count = usize::try_from(snapshot.tool_count).unwrap_or(usize::MAX);
                    (None, count)
                })
                .map_err(|err| err.to_string())
        }
        Err(err) => {
            let failure = crate::mcp_surface::DiscoveryFailure::from_http(&err);
            let message = actionable_discovery_error(&failure.message);
            // 失败也缓存：10 分钟内不重复打同一个坏端点；旧快照同一事务里清掉。
            let recorded = state
                .stores
                .mcp_snapshots
                .record_discovery(
                    &key,
                    DiscoveryRecord::Error {
                        fingerprint,
                        kind: failure.kind,
                        message: message.clone(),
                    },
                )
                .await;
            if let Err(record_err) = recorded {
                tracing::warn!(server = %server.name, error = %record_err, "写连接器发现错误失败");
            }
            Err(message)
        }
    };

    match result {
        Ok((error, count)) => {
            refresh_overlays_for_user(state, user_id).await;
            (error, count)
        }
        Err(error) => {
            refresh_overlays_for_user(state, user_id).await;
            (Some(error), 0)
        }
    }
}

/// 发现失败时给"下一步能做什么"的提示（面板/模型都用得上）。
fn actionable_discovery_error(message: &str) -> String {
    format!(
        "{message}；如果 App 还没有授权，请先在 /apps 连接（POST /api/v1/connected-apps/{{slug}}/connect），完成授权后重试"
    )
}

/// 用户级 server 会进入每个继承它的工作区：overlay 是 best-effort。
async fn refresh_overlays_for_user(state: &AppState, user_id: &str) {
    let Ok(workspaces) = state.stores.workspace.list(user_id, 100).await else {
        return;
    };
    for workspace in workspaces {
        crate::mcp_overlay::refresh_best_effort(state, workspace.id).await;
    }
}

/// connector 的只读视图：server 配置 + 快照里的工具名，**不含任何值**。
async fn connector_view(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let server = match state
        .stores
        .mcp_user
        .get_server(user_id, CONNECTOR_SERVER_NAME)
        .await
    {
        Ok(server) => server,
        Err(McpStoreError::ServerNotFound(_)) => return Ok(Value::Null),
        Err(err) => return Err(err.into()),
    };
    let key = McpServerKey::user(user_id.to_owned(), CONNECTOR_SERVER_NAME.to_owned());
    let snapshot = state.stores.mcp_snapshots.snapshot(&key).await?;
    let tools: Vec<Value> = snapshot
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "read_only": tool.read_only,
            })
        })
        .collect();
    Ok(json!({
        "server": server.name,
        "transport": server.transport.as_str(),
        "placement": server.placement.as_str(),
        "enabled": server.enabled,
        "secret_refs": server.header_refs,
        "tools": tools,
        "tools_synced_at": snapshot.synced_at,
    }))
}

/// 断连一个账号后同步 connector：没账号了删行/删 secret，否则重新发现。
async fn after_account_removed(
    state: &AppState,
    user_id: &str,
    remaining: usize,
) -> Result<Value, IntegrationError> {
    let server = match state
        .stores
        .mcp_user
        .get_server(user_id, CONNECTOR_SERVER_NAME)
        .await
    {
        Ok(server) => server,
        Err(McpStoreError::ServerNotFound(_)) => return Ok(Value::Null),
        Err(err) => return Err(err.into()),
    };

    if remaining == 0 {
        state
            .stores
            .mcp_user
            .delete_server(user_id, CONNECTOR_SERVER_NAME)
            .await?;
        // 只删这一行实际引用的 secret；不碰用户可能手工配置的同名凭据。
        let refs = server.header_refs.clone();
        for name in &refs {
            delete_user_secret_quiet(state, user_id, name).await?;
        }
        refresh_overlays_for_user(state, user_id).await;
        tracing::info!(%user_id, "最后一个连接账号已断开；composio MCP server 已注销");
        return Ok(json!({
            "registered": false,
            "server": CONNECTOR_SERVER_NAME,
            "tools": [],
        }));
    }

    // 还有别的账号：按上游当前状态重新发现，断掉那个 app 的工具立即消失。
    let value = connector_header_value(state, user_id, &server).await?;
    let (error, _) = match value {
        Some(value) => discover_connector(state, user_id, &server, &value).await,
        None => (
            Some("connector 的 vault 凭据缺失，请重新连接 App".to_owned()),
            0,
        ),
    };
    let mut view = connector_view(state, user_id).await?;
    if let Some(view) = view.as_object_mut() {
        view.insert("discovery_error".to_owned(), json!(error));
    }
    Ok(view)
}

/// 读 connector 行引用的 vault 明文（只在连接器维护路径里使用）。
async fn connector_header_value(
    state: &AppState,
    user_id: &str,
    server: &UserMcpServer,
) -> Result<Option<String>, IntegrationError> {
    let Some(name) = server.header_refs.first() else {
        return Ok(None);
    };
    let snapshot = state.stores.mcp.user_vault_snapshot(user_id).await?;
    let Some(ciphertext) = snapshot.ciphertexts.get(name) else {
        return Ok(None);
    };
    Ok(Some(state.secrets.open(ciphertext)?))
}

/// `DELETE /api/v1/connected-apps/accounts/{account_id}`。
pub async fn disconnect(
    state: &AppState,
    user_id: &str,
    account_id: &str,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let Some(account) = state
        .stores
        .integrations
        .get(user_id, PROVIDER, account_id)
        .await?
    else {
        return Err(IntegrationError::NotFound {
            code: "account_not_found",
            message: "连接账号不存在；先在 /apps 连接一个 App 再断开".to_owned(),
        });
    };
    let key = active_key(state, user_id)
        .await?
        .ok_or(IntegrationError::Unconfigured { provider: PROVIDER })?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::DELETE,
            url: upstream_url(
                base,
                &format!("/connected-apps/accounts/{}", encode_segment(account_id)),
            ),
            body: None,
            secret: Some(&key),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    // 上游已经没了（404）等于目标达成；其他失败保留本地行（不假装断开）。
    if !response.status.is_success() && response.status != axum::http::StatusCode::NOT_FOUND {
        return Err(upstream_rejected("上游拒绝断开连接", &response));
    }
    state
        .stores
        .integrations
        .delete(user_id, PROVIDER, &account.account_ref)
        .await?;
    let remaining = state
        .stores
        .integrations
        .list(user_id, PROVIDER)
        .await?
        .len();
    let connector = after_account_removed(state, user_id, remaining).await?;
    Ok(json!({ "ok": true, "connector": connector }))
}

/// 断开该用户的**所有**连接账号（`POST …/connected-apps/revoke-all`）。
///
/// 逐条走同一个 [`disconnect`]：上游 404 也算达成、别的失败保留本地行。
/// 一条都没有时是幂等成功（`revoked: 0`），不打上游、也不需要配置。
pub async fn revoke_all(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let accounts = state.stores.integrations.list(user_id, PROVIDER).await?;
    let mut revoked = 0_u64;
    for account in &accounts {
        disconnect(state, user_id, &account.account_ref).await?;
        revoked += 1;
    }
    Ok(json!({ "ok": true, "revoked": revoked }))
}

/// `PUT /api/v1/connected-apps/key`。
pub async fn save_key(
    state: &AppState,
    user_id: &str,
    body: &PutKeyBody,
) -> Result<Value, IntegrationError> {
    require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let api_key = body.api_key.trim();
    if api_key.is_empty() || api_key.len() > 4096 || !api_key.is_ascii() {
        return Err(IntegrationError::BadRequest {
            code: "invalid_api_key",
            message: "api_key 必须是 1-4096 字节的 ASCII 字符串".to_owned(),
        });
    }
    put_user_secret(
        state,
        user_id,
        CONNECTOR_DIRECT_SECRET,
        api_key,
        "Composio project key (user-scoped vault secret).",
    )
    .await?;
    refresh_connector_after_key_change(state, user_id).await?;
    list(state, user_id).await
}

/// 用户 key 换了以后，如果 composio 行用的是直接模式，重新发现一次工具面。
async fn refresh_connector_after_key_change(
    state: &AppState,
    user_id: &str,
) -> Result<(), IntegrationError> {
    let Ok(server) = state
        .stores
        .mcp_user
        .get_server(user_id, CONNECTOR_SERVER_NAME)
        .await
    else {
        return Ok(());
    };
    if server.header_refs.first().map(String::as_str) != Some(CONNECTOR_DIRECT_SECRET) {
        return Ok(());
    }
    if let Some(value) = connector_header_value(state, user_id, &server).await? {
        let _ = discover_connector(state, user_id, &server, &value).await;
    }
    Ok(())
}

/// `DELETE /api/v1/connected-apps/key`。
pub async fn clear_key(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    delete_user_secret_quiet(state, user_id, CONNECTOR_DIRECT_SECRET).await?;

    // 直接模式的 connector 行没有 key 就没法工作：
    // - 部署 key 兜底 → 把部署 key 写回 vault 并重新发现；
    // - 没有兜底 → 注销 server（工具立即消失），不给一个注定失败的配置行。
    let server = state
        .stores
        .mcp_user
        .get_server(user_id, CONNECTOR_SERVER_NAME)
        .await;
    if let Ok(server) = server
        && server.header_refs.first().map(String::as_str) == Some(CONNECTOR_DIRECT_SECRET)
    {
        if let Some(deployment) = deployment_key(state) {
            put_user_secret(
                state,
                user_id,
                CONNECTOR_DIRECT_SECRET,
                deployment,
                "Composio project key (deployment fallback).",
            )
            .await?;
            refresh_connector_after_key_change(state, user_id).await?;
        } else {
            state
                .stores
                .mcp_user
                .delete_server(user_id, CONNECTOR_SERVER_NAME)
                .await?;
            refresh_overlays_for_user(state, user_id).await;
        }
    }
    list(state, user_id).await
}

fn upstream_rejected(
    message: &str,
    response: &crate::integrations::UpstreamResponse,
) -> IntegrationError {
    IntegrationError::UpstreamUnavailable {
        provider: PROVIDER,
        message: format!("{message}（上游 {}）", response.status.as_u16()),
    }
}

//! MCP 第三方 OAuth 的领域逻辑：state / PKCE、token 交换、`provider_config` 形状、
//! 以及工具发现的可注入边界。
//!
//! # 密钥边界（不可退让）
//!
//! OAuth 换来的 `access_token` / `refresh_token` 与用户上传的 `client_secret`
//! **一律不落明文**：由 [`crate::secrets::SecretBox`]（AES-256-GCM）封装成
//! `v1:<nonce>:<ct>` 字符串，存进 `mcp_servers.provider_config.oauth`。响应视图
//! 里没有这个字段，日志里也从不打印请求/响应体——`exchange_code` 的注释写清了
//! "上游错误体不落地"的原因（AS 可能把 client_id 甚至 refresh_token 回显在错误里）。
//!
//! # 为什么发现是可注入的 trait
//!
//! `refresh-schemas` 要真的连上 MCP server 拉 `tools/list`；契约测试不能打外网，
//! 所以 [`McpToolDiscovery`] 是 trait，测试注入一个计数的假实现，生产默认走
//! [`HttpMcpDiscovery`]（JSON-RPC over HTTP，支持 JSON 与 SSE 两种应答）。

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use roostbot_store::SnapshotToolDraft;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 待授权 state 的有效期（秒）。与 `mcp_surface::MCP_OAUTH_STATE_TTL_SECONDS` 一致。
pub const OAUTH_STATE_TTL_SECONDS: u64 = 600;

/// token 端点的超时：授权码换 token 是同步交互，卡住比失败更糟。
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);
/// 发现工具（initialize + tools/list 两次往返）的超时。
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------- provider_config

/// `provider_config.oauth` 的形状。
///
/// **秘密字段只存密文**：`client_secret` / `access_token` / `refresh_token` 都是
/// `SecretBox` 的输出。`Debug` 手写，把三者标成 `<sealed>`，避免任何 `{:?}` 泄漏
/// 密文（密文虽不可直接读，但也不该进日志）。
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// `v1:` 密文（用户上传的机密客户端 secret）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// 上传时固化的回跳地址；start 请求可覆盖。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    /// `v1:` 密文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// `v1:` 密文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// RFC 3339；`None` = 上游没给 `expires_in`（不过期或未知）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<String>,
}

impl fmt::Debug for OAuthProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sealed = |value: &Option<String>| value.as_ref().map_or("<absent>", |_| "<sealed>");
        f.debug_struct("OAuthProviderConfig")
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("client_id", &self.client_id)
            .field("client_secret", &sealed(&self.client_secret))
            .field("scope", &self.scope)
            .field("redirect_uri", &self.redirect_uri)
            .field("access_token", &sealed(&self.access_token))
            .field("refresh_token", &sealed(&self.refresh_token))
            .field("token_type", &self.token_type)
            .field("expires_at", &self.expires_at)
            .field("connected_at", &self.connected_at)
            .finish()
    }
}

impl OAuthProviderConfig {
    /// 是否已有可用的授权端点 + client_id（能发起一次授权）。
    #[must_use]
    pub fn can_authorize(&self) -> bool {
        self.authorization_endpoint
            .as_deref()
            .is_some_and(|value| !value.is_empty())
            && self
                .client_id
                .as_deref()
                .is_some_and(|value| !value.is_empty())
    }

    /// 是否已换到 token（可用于 refresh-schemas）。
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.access_token.is_some()
    }
}

/// 从 `provider_config` 读 `oauth` 段；不是对象 / 缺段 → `None`。
#[must_use]
pub fn read_oauth(provider_config: &serde_json::Value) -> Option<OAuthProviderConfig> {
    serde_json::from_value(provider_config.get("oauth")?.clone()).ok()
}

/// 把 `oauth` 段写回 `provider_config`（保留其它键，例如插件自己的元数据）。
#[must_use]
pub fn write_oauth(
    provider_config: &serde_json::Value,
    oauth: &OAuthProviderConfig,
) -> serde_json::Value {
    let mut object = match provider_config {
        serde_json::Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    match serde_json::to_value(oauth) {
        Ok(value) => {
            object.insert("oauth".to_owned(), value);
        }
        // `OAuthProviderConfig` 只有字符串字段，序列化不会失败；真失败时宁可不写，
        // 也不要把一个半截的 `oauth` 段落库。
        Err(err) => tracing::error!(error = %err, "OAuth provider_config 序列化失败"),
    }
    serde_json::Value::Object(object)
}

// ---------------------------------------------------------------- state / PKCE

/// 32 字节 URL-safe 随机串。`state` 与 PKCE verifier 都用它。
#[must_use]
pub fn random_token() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机源不可用");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// PKCE S256 的 `code_challenge`。
#[must_use]
pub fn code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// 拼授权 URL。`authorize_endpoint` 已经带 query 时用 `&` 续接。
///
/// 除 `response_type` / `client_id` / `redirect_uri` / `state` 外，固定带上
/// PKCE（`S256`）：授权码即使被截获，没有 verifier 也换不到 token。
#[must_use]
pub fn build_authorize_url(
    authorize_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    scope: Option<&str>,
    challenge: &str,
) -> String {
    use crate::mcp_surface::percent_encode;

    let mut url = authorize_endpoint.to_owned();
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str("response_type=code&client_id=");
    url.push_str(&percent_encode(client_id));
    url.push_str("&redirect_uri=");
    url.push_str(&percent_encode(redirect_uri));
    url.push_str("&state=");
    url.push_str(&percent_encode(state));
    url.push_str("&code_challenge=");
    url.push_str(&percent_encode(challenge));
    url.push_str("&code_challenge_method=S256");
    if let Some(scope) = scope.filter(|value| !value.trim().is_empty()) {
        url.push_str("&scope=");
        url.push_str(&percent_encode(scope));
    }
    url
}

// ---------------------------------------------------------------- token exchange

/// token 端点返回的、**尚未加密**的一组 token。
///
/// 不要为它 derive `Debug`/`Serialize`：它的生命周期只覆盖"响应 → `SecretBox::seal`"。
pub struct TokenBundle {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub scope: Option<String>,
    pub expires_in: Option<u64>,
}

/// 换取失败的三类。对外统一 `oauth_exchange_failed`；内部分开只为日志与测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthExchangeError {
    /// 传输层失败（DNS / 连接 / 超时）——请求可能没到，也可能到了没回来。
    Transport,
    /// 上游回了非 2xx。**响应体不读、不记**（可能回显 client_id / token）。
    Rejected(u16),
    /// 200 但形状不对（缺 access_token / 不是 JSON）。
    Invalid,
}

impl OAuthExchangeError {
    /// 稳定的错误码（前端据此区分"去登录"和"配置错"）。
    #[must_use]
    pub const fn code(self) -> &'static str {
        "oauth_exchange_failed"
    }

    /// 给人看的、**不含上游响应体**的一句话。
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Transport => "token 端点不可达",
            Self::Rejected(_) => "token 端点拒绝了这次授权",
            Self::Invalid => "token 端点返回了无法解析的响应",
        }
    }
}

impl fmt::Display for OAuthExchangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

fn token_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(TOKEN_TIMEOUT)
        // 不跟随重定向：授权码只该交给登记过的 token 端点，跳转可能把它带去别处。
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("构造 OAuth HTTP 客户端失败")
}

fn bundle_from_json(value: &serde_json::Value) -> Result<TokenBundle, OAuthExchangeError> {
    let access_token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or(OAuthExchangeError::Invalid)?
        .to_owned();
    let string_field = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|raw| !raw.is_empty())
            .map(str::to_owned)
    };
    let expires_in = match value.get("expires_in") {
        Some(serde_json::Value::Number(number)) => number.as_u64(),
        Some(serde_json::Value::String(raw)) => raw.trim().parse::<u64>().ok(),
        _ => None,
    };
    Ok(TokenBundle {
        access_token,
        refresh_token: string_field("refresh_token"),
        token_type: string_field("token_type").unwrap_or_else(|| "Bearer".to_owned()),
        scope: string_field("scope"),
        expires_in,
    })
}

/// 授权码换 token（RFC 6749 §4.1.3 + PKCE）。
///
/// # Errors
/// 传输失败 / 非 2xx / 形状不对 → [`OAuthExchangeError`]。**上游响应体既不返回也
/// 不记日志**：AS 允许在错误体里回显 client_id、甚至 refresh_token。
pub async fn exchange_code(
    token_endpoint: &str,
    client_id: &str,
    client_secret: Option<&str>,
    redirect_uri: &str,
    code: &str,
    code_verifier: &str,
) -> Result<TokenBundle, OAuthExchangeError> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", code_verifier),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    }
    post_token_at(token_endpoint, &form).await
}

/// 用 refresh token 续期（只在上游给了 refresh token 时可用）。
///
/// # Errors
/// 与 [`exchange_code`] 相同。
pub async fn refresh_token(
    token_endpoint: &str,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<TokenBundle, OAuthExchangeError> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    }
    post_token_at(token_endpoint, &form).await
}

/// RFC 6749 §4.1.3 要的 `application/x-www-form-urlencoded` 体。
fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                crate::mcp_surface::percent_encode(key),
                crate::mcp_surface::percent_encode(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

async fn post_token_at(
    token_endpoint: &str,
    form: &[(&str, &str)],
) -> Result<TokenBundle, OAuthExchangeError> {
    let response = token_client()
        .post(token_endpoint)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_encode(form))
        .send()
        .await
        .map_err(|_| OAuthExchangeError::Transport)?;
    if !response.status().is_success() {
        return Err(OAuthExchangeError::Rejected(response.status().as_u16()));
    }
    let value = response
        .json::<serde_json::Value>()
        .await
        .map_err(|_| OAuthExchangeError::Invalid)?;
    bundle_from_json(&value)
}

// ---------------------------------------------------------------- discovery

/// 工具发现的失败。**不含上游响应体**（可能带回 token 或内部地址）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpDiscoveryError {
    /// server 没有可连的 HTTP/SSE 地址。
    NoEndpoint,
    /// 连接 / 超时 / 非 2xx。
    Transport(String),
    /// 响应不是可解析的 JSON-RPC。
    Protocol(String),
}

impl fmt::Display for McpDiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoEndpoint => f.write_str("server 没有可连的 HTTP/SSE 地址"),
            Self::Transport(message) | Self::Protocol(message) => f.write_str(message),
        }
    }
}

/// 拉一轮 `tools/list` 的可注入边界。
#[async_trait]
pub trait McpToolDiscovery: Send + Sync + fmt::Debug {
    async fn discover(
        &self,
        server_url: &str,
        access_token: &str,
    ) -> Result<Vec<SnapshotToolDraft>, McpDiscoveryError>;
}

/// 生产实现：JSON-RPC over HTTP（Streamable HTTP 的最小握手）。
///
/// 流程：`initialize` → `notifications/initialized` → `tools/list`。
/// `Mcp-Session-Id` 头在 initialize 之后必须回带；SSE 应答取 `data:` 行里的 JSON。
#[derive(Debug, Clone)]
pub struct HttpMcpDiscovery {
    client: reqwest::Client,
}

impl Default for HttpMcpDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpMcpDiscovery {
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DISCOVERY_TIMEOUT)
    }

    /// 自定义超时：预设 MCP（`crate::mcp_presets`）在装配工具面时会拉一次
    /// `tools/list`，那里的等待是**回合内**的成本，比 OAuth 的 20s 更该保守。
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("构造 MCP 发现 HTTP 客户端失败"),
        }
    }

    async fn rpc(
        &self,
        url: &str,
        token: &str,
        session: Option<&str>,
        body: &serde_json::Value,
    ) -> Result<(serde_json::Value, Option<String>), McpDiscoveryError> {
        let mut request = self
            .client
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(body);
        // 空 token = 这个 server 不要鉴权（本地/内网预设），不发 `authorization: Bearer `
        // 这种半截头：有的网关会因此回 400，而"没有凭据"本来就不该伪造凭据。
        if !token.is_empty() {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = request
            .send()
            .await
            .map_err(|err| McpDiscoveryError::Transport(format!("连接 MCP server 失败: {err}")))?;
        let status = response.status();
        let session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if !status.is_success() {
            return Err(McpDiscoveryError::Transport(format!(
                "MCP server 返回 {status}"
            )));
        }
        let text = response
            .text()
            .await
            .map_err(|err| McpDiscoveryError::Transport(format!("读 MCP 应答失败: {err}")))?;
        let value = parse_json_rpc_text(&text)?;
        Ok((value, session))
    }
}

/// 解析 JSON-RPC 应答：整段 JSON，或 SSE 的 `data:` 行（取第一个有 `result`/`error` 的）。
fn parse_json_rpc_text(text: &str) -> Result<serde_json::Value, McpDiscoveryError> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        return Ok(value);
    }
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(data)
            && (value.get("result").is_some() || value.get("error").is_some())
        {
            return Ok(value);
        }
    }
    Err(McpDiscoveryError::Protocol(
        "MCP server 应答既不是 JSON 也不是 SSE".to_owned(),
    ))
}

#[async_trait]
impl McpToolDiscovery for HttpMcpDiscovery {
    async fn discover(
        &self,
        server_url: &str,
        access_token: &str,
    ) -> Result<Vec<SnapshotToolDraft>, McpDiscoveryError> {
        let initialize = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "roostbot", "version": "0.1.0"}
            }
        });
        let (_, session) = self
            .rpc(server_url, access_token, None, &initialize)
            .await?;
        // initialized 是通知（无 id、不期待应答）。失败不致命：很多实现直接接受
        // 紧接着的 tools/list。
        let notified = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let _ = self
            .rpc(server_url, access_token, session.as_deref(), &notified)
            .await;
        let list = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        let (value, _) = self
            .rpc(server_url, access_token, session.as_deref(), &list)
            .await?;
        if let Some(error) = value.get("error") {
            return Err(McpDiscoveryError::Protocol(format!(
                "tools/list 失败: {}",
                error
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("未知错误")
            )));
        }
        let tools = value
            .get("result")
            .and_then(|result| result.get("tools"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                McpDiscoveryError::Protocol("tools/list 应答缺 result.tools".to_owned())
            })?;
        let mut drafts = Vec::with_capacity(tools.len());
        for tool in tools {
            let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if name.trim().is_empty() {
                continue;
            }
            let description = tool
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({"type": "object"}));
            drafts.push(SnapshotToolDraft::new(name, description, schema));
        }
        Ok(drafts)
    }
}

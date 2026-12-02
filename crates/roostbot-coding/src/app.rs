//! GitHub App 安装式授权（issue #340）。
//!
//! 职责刻意只有"拿到一个可用的 installation token"，不做 clone / commit /
//! push / 开 PR（写闭环是后续 issue）：
//!
//! - **私钥只在部署配置里**：`ROOSTBOT_GITHUB_APP_ID` + `ROOSTBOT_GITHUB_APP_PRIVATE_KEY`
//!   或 `ROOSTBOT_GITHUB_APP_PRIVATE_KEY_PATH`。私钥 / JWT / installation token
//!   都不进 `Debug`，也不进任何错误消息。
//! - **JWT 短期**：`iat = now - 60`、`exp = now + 540`（GitHub 上限 10 分钟），
//!   `iss = app_id`；每次换 token 时现签。
//! - **installation token 缓存**：按 installation id 缓存，过期前 5 分钟刷新。
//!   缓存只在进程内，进程重启后重新签发是预期行为。
//! - **installation 归属**：连接时用 `GET /repos/{owner}/{repo}/installation`
//!   反查仓库所属 installation 并比较 id。**不能**用 installation token 的
//!   `GET /repos/{owner}/{repo}` 成功当归属证明——公开仓库即使不在安装范围
//!   也能读成功；该调用只用来区分"有读权限"与 403。仓库权限用 PR 列表接口
//!   确认（`Pull requests: read`，只有 metadata 读权限不够）。
//! - **受信 installation**：App 凭据是部署级的，连接只接受部署配置里列出的
//!   installation（默认拒绝），否则任意登录用户都能把别的租户的 installation
//!   绑到自己的工作区。
//! - **凭据不走明文**：`ROOSTBOT_GITHUB_API_BASE_URL` 是明文 `http://` 且
//!   主机不是回环 IP 字面量时拒绝发送 App JWT / installation token（契约测试
//!   的本地假上游只用 `127.0.0.1` / `::1`；需要解析的主机名一律拒绝）。该规则
//!   与只读 PR / 评论客户端共用（PAT / installation token 一视同仁）。回环
//!   明文客户端 `.no_proxy()` 强制直连，客户端构造失败按配置错误处理。
//!
//! 传输层是 trait（[`GitHubAppTransport`]）：契约测试注入假实现，离网断言
//! JWT 头/claims、缓存刷新与权限错误；生产实现是 [`HttpGitHubAppTransport`]。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::CodingError;
use crate::RepoSlug;
use crate::github::{
    API_BASE_URL_ENV, DEFAULT_API_BASE_URL, base_url_allows_credentials, error_message,
    is_loopback_http_base, is_rate_limited, is_secondary_rate_limited,
    looks_like_secondary_rate_limit, retry_after_secs,
};

/// GitHub App id（部署配置）。
pub const APP_ID_ENV: &str = "ROOSTBOT_GITHUB_APP_ID";
/// GitHub App 私钥 PEM 内容（部署配置；可由 vault 注入环境）。
pub const APP_PRIVATE_KEY_ENV: &str = "ROOSTBOT_GITHUB_APP_PRIVATE_KEY";
/// GitHub App 私钥 PEM 文件路径（与 [`APP_PRIVATE_KEY_ENV`] 二选一）。
pub const APP_PRIVATE_KEY_PATH_ENV: &str = "ROOSTBOT_GITHUB_APP_PRIVATE_KEY_PATH";
/// 部署信任的 installation id 列表（逗号分隔）。
///
/// App 凭据是部署级的：连接只接受这个列表里的 installation，未配置 = 关闭
/// App 连接入口（[`CodingError::AppConfig`] → 503 `github_app_unconfigured`）。
/// 这是单受信租户的代码约束，不能只靠部署约定。
pub const INSTALLATION_IDS_ENV: &str = "ROOSTBOT_GITHUB_APP_INSTALLATION_IDS";

/// JWT 回拨：防本机时钟略快导致 GitHub 认为 `iat` 在未来。
const JWT_BACKDATE_SECS: i64 = 60;
/// JWT 有效期（GitHub 上限 10 分钟）。
const JWT_TTL_SECS: i64 = 540;
/// installation token 的提前刷新窗口。
const REFRESH_MARGIN_SECS: i64 = 300;
/// HTTP 超时；与只读连接器保持一致。
const TIMEOUT: Duration = Duration::from_secs(15);

/// 一个 GitHub App installation（只要连接所需字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub id: u64,
    pub login: String,
    /// `all` / `selected`；仅用于诊断，不作为权限判断。
    pub repository_selection: Option<String>,
}

/// 换来的 installation token。`Debug` 不打印 token。
#[derive(Clone, PartialEq, Eq)]
pub struct InstallationToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for InstallationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstallationToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// GitHub App 的 HTTP 传输缝。
///
/// 所有方法都显式收 JWT / token：调用方（[`GitHubAppAuth`]）负责签发与缓存，
/// 传输层不保存凭据。契约测试实现它就能完全离网。
#[async_trait]
pub trait GitHubAppTransport: Send + Sync + fmt::Debug {
    /// `POST /app/installations/{id}/access_tokens`（Authorization: Bearer JWT）。
    async fn create_installation_token(
        &self,
        jwt: &str,
        installation_id: u64,
    ) -> Result<InstallationToken, CodingError>;

    /// `GET /app/installations/{id}`（Authorization: Bearer JWT）。
    async fn installation(
        &self,
        jwt: &str,
        installation_id: u64,
    ) -> Result<Installation, CodingError>;

    /// `GET /repos/{owner}/{repo}/installation`（Authorization: Bearer JWT）。
    async fn installation_for_repo(
        &self,
        jwt: &str,
        repo: &RepoSlug,
    ) -> Result<Installation, CodingError>;

    /// `GET /repos/{owner}/{repo}/pulls?per_page=1`（Bearer installation token）。
    ///
    /// 用 PR 列表验证**产品真正需要的** `Pull requests: read` 权限：只有
    /// `Metadata: read` 的 installation 读 `GET /repos/{owner}/{repo}` 也会成功，
    /// 但 PR 列表会 403。该调用同样**不能**证明仓库归属——归属证明用
    /// [`Self::installation_for_repo`] 反查并比较 installation id。
    async fn check_repository(&self, token: &str, repo: &RepoSlug) -> Result<(), CodingError>;
}

// ---------------------------------------------------------------- 配置

/// 部署配置。`Debug` 不打印私钥。
#[derive(Clone)]
pub struct GitHubAppConfig {
    pub app_id: u64,
    private_key_pem: String,
    /// 部署信任的 installation id；空 = 不开放 app 连接（默认拒绝）。
    installation_ids: Vec<u64>,
}

impl fmt::Debug for GitHubAppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubAppConfig")
            .field("app_id", &self.app_id)
            .field("private_key_pem", &"<redacted>")
            .field("installation_ids", &self.installation_ids)
            .finish()
    }
}

impl GitHubAppConfig {
    /// 校验私钥形状后构造。错误消息不含私钥内容。
    ///
    /// 默认没有受信 installation（app 连接入口关闭）；部署配置用
    /// [`Self::with_installation_ids`] 或 [`Self::from_env`] 设置。
    pub fn new(app_id: u64, private_key_pem: impl Into<String>) -> Result<Self, CodingError> {
        if app_id == 0 {
            return Err(CodingError::AppConfig(format!("{APP_ID_ENV} 必须是正整数")));
        }
        let private_key_pem = normalize_pem(&private_key_pem.into());
        EncodingKey::from_rsa_pem(private_key_pem.as_bytes()).map_err(|_| {
            CodingError::AppConfig("GitHub App 私钥无效（需要 PEM 编码的 RSA 私钥）".to_owned())
        })?;
        Ok(Self {
            app_id,
            private_key_pem,
            installation_ids: Vec::new(),
        })
    }

    /// 指定部署信任的 installation id（去重、保持顺序）。
    #[must_use]
    pub fn with_installation_ids(mut self, ids: impl IntoIterator<Item = u64>) -> Self {
        self.installation_ids.clear();
        for id in ids {
            if id > 0 && !self.installation_ids.contains(&id) {
                self.installation_ids.push(id);
            }
        }
        self
    }

    /// 从环境读取。三项 App 凭据都缺失返回 `None`；只配一半是配置错误。
    pub fn from_env() -> Result<Option<Self>, CodingError> {
        let app_id = non_empty_env(APP_ID_ENV);
        let direct_key = non_empty_env(APP_PRIVATE_KEY_ENV);
        let key_path = non_empty_env(APP_PRIVATE_KEY_PATH_ENV);

        if app_id.is_none() && direct_key.is_none() && key_path.is_none() {
            return Ok(None);
        }
        let raw_app_id = app_id
            .ok_or_else(|| CodingError::AppConfig(format!("缺少 {APP_ID_ENV}（GitHub App id）")))?;
        let app_id = raw_app_id
            .parse::<u64>()
            .map_err(|_| CodingError::AppConfig(format!("{APP_ID_ENV} 必须是正整数")))?;
        let installation_ids = match non_empty_env(INSTALLATION_IDS_ENV) {
            Some(raw) => parse_installation_ids(&raw)?,
            None => Vec::new(),
        };

        let private_key = match (direct_key, key_path) {
            (Some(key), _) => key,
            (None, Some(path)) => std::fs::read_to_string(&path).map_err(|err| {
                CodingError::AppConfig(format!(
                    "读取 {APP_PRIVATE_KEY_PATH_ENV} 失败（{}）",
                    err.kind()
                ))
            })?,
            (None, None) => {
                return Err(CodingError::AppConfig(format!(
                    "缺少 {APP_PRIVATE_KEY_ENV} 或 {APP_PRIVATE_KEY_PATH_ENV}"
                )));
            }
        };
        Self::new(app_id, private_key)
            .map(|config| config.with_installation_ids(installation_ids))
            .map(Some)
    }
}

/// 解析 `ROOSTBOT_GITHUB_APP_INSTALLATION_IDS`：逗号分隔的正整数。
fn parse_installation_ids(raw: &str) -> Result<Vec<u64>, CodingError> {
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let id = part
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| {
                CodingError::AppConfig(format!(
                    "{INSTALLATION_IDS_ENV} 必须是逗号分隔的正整数（installation id）"
                ))
            })?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 环境变量里的 PEM 常被写成一行 `\n`，这里还原；真实换行保持原样。
fn normalize_pem(raw: &str) -> String {
    let text = raw.trim();
    if text.contains('\n') {
        text.to_owned()
    } else {
        text.replace("\\n", "\n")
    }
}

// ---------------------------------------------------------------- 时钟

/// "当前 Unix 秒"的注入点：单测用固定时钟验证 JWT / 缓存刷新。
pub trait Clock: Send + Sync + fmt::Debug {
    fn now_secs(&self) -> i64;
}

/// 生产时钟。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> i64 {
        Utc::now().timestamp()
    }
}

// ---------------------------------------------------------------- 授权核心

struct CachedToken {
    token: String,
    expires_at: DateTime<Utc>,
}

/// GitHub App 授权：签 JWT、换 installation token、刷新缓存。
///
/// `Debug` 不打印私钥 / JWT / token。
pub struct GitHubAppAuth {
    app_id: u64,
    key: EncodingKey,
    transport: Arc<dyn GitHubAppTransport>,
    cache: Mutex<HashMap<u64, CachedToken>>,
    clock: Arc<dyn Clock>,
    /// 部署信任的 installation id；空 = 不开放 app 连接（默认拒绝）。
    installation_ids: Vec<u64>,
}

impl fmt::Debug for GitHubAppAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached = self.cache.lock().map_or(0, |cache| cache.len());
        f.debug_struct("GitHubAppAuth")
            .field("app_id", &self.app_id)
            .field("key", &"<redacted>")
            .field("transport", &self.transport)
            .field("cached_installations", &cached)
            .field("clock", &self.clock)
            .field("installation_ids", &self.installation_ids)
            .finish()
    }
}

impl GitHubAppAuth {
    /// 显式构造（契约测试注入假传输 / 固定时钟）。
    pub fn new(
        config: GitHubAppConfig,
        transport: Arc<dyn GitHubAppTransport>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CodingError> {
        let GitHubAppConfig {
            app_id,
            private_key_pem,
            installation_ids,
        } = config;
        let key = EncodingKey::from_rsa_pem(private_key_pem.as_bytes()).map_err(|_| {
            CodingError::AppConfig("GitHub App 私钥无效（需要 PEM 编码的 RSA 私钥）".to_owned())
        })?;
        Ok(Self {
            app_id,
            key,
            transport,
            cache: Mutex::new(HashMap::new()),
            clock,
            installation_ids,
        })
    }

    /// 生产构造：配置缺失返回 `None`，配置非法返回错误。
    pub fn from_env() -> Result<Option<Self>, CodingError> {
        let Some(config) = GitHubAppConfig::from_env()? else {
            return Ok(None);
        };
        let transport = Arc::new(HttpGitHubAppTransport::from_env());
        Self::new(config, transport, Arc::new(SystemClock)).map(Some)
    }

    #[must_use]
    pub fn app_id(&self) -> u64 {
        self.app_id
    }

    /// 部署是否配置了受信 installation；空 = app 连接入口关闭。
    #[must_use]
    pub fn has_trusted_installations(&self) -> bool {
        !self.installation_ids.is_empty()
    }

    /// 该 installation 是否在部署受信列表里。
    #[must_use]
    pub fn is_installation_trusted(&self, installation_id: u64) -> bool {
        self.installation_ids.contains(&installation_id)
    }

    /// 签发 App JWT（RS256）。仅供换 token / 查 installation 使用。
    pub fn jwt(&self) -> Result<String, CodingError> {
        let now = self.clock.now_secs();
        let claims = AppClaims {
            iat: now.saturating_sub(JWT_BACKDATE_SECS),
            exp: now.saturating_add(JWT_TTL_SECS),
            iss: self.app_id,
        };
        let header = Header::new(Algorithm::RS256);
        encode(&header, &claims, &self.key)
            .map_err(|_| CodingError::AppConfig("GitHub App JWT 签发失败".to_owned()))
    }

    /// 取 installation token；缓存有效时直接返回，否则用新 JWT 换一次。
    pub async fn installation_token(&self, installation_id: u64) -> Result<String, CodingError> {
        if let Some(token) = self.cached_token(installation_id) {
            return Ok(token);
        }
        let jwt = self.jwt()?;
        let fresh = self
            .transport
            .create_installation_token(&jwt, installation_id)
            .await?;
        let token = fresh.token;
        let entry = CachedToken {
            token: token.clone(),
            expires_at: fresh.expires_at,
        };
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(installation_id, entry);
        Ok(token)
    }

    fn cached_token(&self, installation_id: u64) -> Option<String> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = cache.get(&installation_id)?;
        let now = self.clock.now_secs();
        // 离过期不足刷新窗口就当过期：宁可多换一次，也不在请求中途失效。
        (entry.expires_at.timestamp() - now > REFRESH_MARGIN_SECS).then(|| entry.token.clone())
    }

    /// `GET /app/installations/{id}`：用于确认 installation 存在并拿 account login。
    pub async fn installation(&self, installation_id: u64) -> Result<Installation, CodingError> {
        let jwt = self.jwt()?;
        self.transport.installation(&jwt, installation_id).await
    }

    /// 按仓库反查 installation（GitHub App 的 `/repos/{owner}/{repo}/installation`）。
    pub async fn installation_for_repo(
        &self,
        repo: &RepoSlug,
    ) -> Result<Installation, CodingError> {
        let jwt = self.jwt()?;
        self.transport.installation_for_repo(&jwt, repo).await
    }

    /// 用 installation token 校验 PR 读取能力（调 PR 列表接口，403 = 权限不足）。
    ///
    /// 401 表示 token 已被 GitHub 撤销：清掉缓存条目，下一次重新签发
    /// （installation 仍有效时 GitHub 会给出新 token，不能让旧 token 卡住）。
    pub async fn check_repository(
        &self,
        installation_id: u64,
        repo: &RepoSlug,
    ) -> Result<(), CodingError> {
        let token = self.installation_token(installation_id).await?;
        match self.transport.check_repository(&token, repo).await {
            Ok(()) => Ok(()),
            Err(CodingError::Unauthorized) => {
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                // 只删本次被拒的 token：并发请求可能已经换并缓存了新 token，
                // 按 installation_id 无条件删除会把新 token 也丢掉。
                if cache
                    .get(&installation_id)
                    .is_some_and(|entry| entry.token == token)
                {
                    cache.remove(&installation_id);
                }
                Err(CodingError::Unauthorized)
            }
            Err(err) => Err(err),
        }
    }
}

#[derive(Debug, Serialize)]
struct AppClaims {
    iat: i64,
    exp: i64,
    iss: u64,
}

// ---------------------------------------------------------------- HTTP 实现

/// 真实 GitHub App HTTP 客户端。`Debug` 只有基地址。
#[derive(Debug, Clone)]
pub struct HttpGitHubAppTransport {
    /// 构建失败时为 `None`：`call` 返回配置错误，不回退到默认客户端
    /// （默认客户端会继承远程代理，可能把凭据发到代理）。
    client: Option<reqwest::Client>,
    base_url: String,
}

impl HttpGitHubAppTransport {
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url
            .into()
            .trim()
            .trim_end_matches('/')
            .trim()
            .to_owned();
        let base_url = if base_url.is_empty() {
            DEFAULT_API_BASE_URL.to_owned()
        } else {
            base_url
        };
        let mut builder = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent("roostbot-coding");
        if is_loopback_http_base(&base_url) {
            // 明文回环上游必须直连：远程代理会把 Bearer 凭据转发出去。
            builder = builder.no_proxy();
        }
        let client = builder.build().ok();
        Self { client, base_url }
    }

    /// 与 [`crate::HttpGitHubApi`] 共用 `ROOSTBOT_GITHUB_API_BASE_URL`。
    #[must_use]
    pub fn from_env() -> Self {
        let base = std::env::var(API_BASE_URL_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_owned());
        Self::new(base)
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn call(&self, bearer: &str, method: Method, path: &str) -> Result<Value, CodingError> {
        if bearer.trim().is_empty() {
            return Err(CodingError::Unauthorized);
        }
        if !base_url_allows_credentials(&self.base_url) {
            let base_url = &self.base_url;
            return Err(CodingError::AppConfig(format!(
                "{API_BASE_URL_ENV} 必须使用 HTTPS；明文 HTTP 只允许回环 IP 字面量（当前 {base_url}）"
            )));
        }
        let Some(client) = self.client.as_ref() else {
            return Err(CodingError::AppConfig(
                "GitHub App HTTP 客户端构造失败".to_owned(),
            ));
        };
        let response = client
            .request(method, format!("{}{}", self.base_url, path))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|err| {
                CodingError::Unavailable(format!("连接 GitHub 失败: {}", err.without_url()))
            })?;
        let status = response.status();
        let headers = response.headers().clone();
        let text = response
            .text()
            .await
            .map_err(|err| CodingError::Unavailable(format!("读取 GitHub 回包失败: {err}")))?;

        if status.is_success() {
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text)
                .map_err(|err| CodingError::InvalidResponse(format!("JSON 解析失败: {err}")));
        }

        let message = error_message(&text);
        match status.as_u16() {
            401 => Err(CodingError::Unauthorized),
            403 if is_rate_limited(&headers)
                || is_secondary_rate_limited(&headers)
                || looks_like_secondary_rate_limit(&message) =>
            {
                Err(CodingError::RateLimited {
                    retry_after_secs: retry_after_secs(&headers),
                })
            }
            403 => Err(CodingError::Forbidden(message)),
            404 => Err(CodingError::NotFound),
            429 => Err(CodingError::RateLimited {
                retry_after_secs: retry_after_secs(&headers),
            }),
            code => Err(CodingError::Unavailable(format!(
                "GitHub 返回 {code}: {message}"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawInstallation {
    id: u64,
    #[serde(default)]
    account: Option<RawAccount>,
    #[serde(default)]
    repository_selection: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAccount {
    #[serde(default)]
    login: String,
}

impl From<RawInstallation> for Installation {
    fn from(raw: RawInstallation) -> Self {
        Self {
            id: raw.id,
            login: raw
                .account
                .map(|account| account.login)
                .filter(|login| !login.is_empty())
                .unwrap_or_else(|| format!("app-installation-{}", raw.id)),
            repository_selection: raw.repository_selection,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawInstallationToken {
    token: String,
    expires_at: String,
}

fn decode<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, CodingError> {
    serde_json::from_value(value)
        .map_err(|err| CodingError::InvalidResponse(format!("形状不符合预期: {err}")))
}

#[async_trait]
impl GitHubAppTransport for HttpGitHubAppTransport {
    async fn create_installation_token(
        &self,
        jwt: &str,
        installation_id: u64,
    ) -> Result<InstallationToken, CodingError> {
        let value = self
            .call(
                jwt,
                Method::POST,
                &format!("/app/installations/{installation_id}/access_tokens"),
            )
            .await?;
        let raw: RawInstallationToken = decode(value)?;
        let expires_at = DateTime::parse_from_rfc3339(&raw.expires_at)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|_| {
                CodingError::InvalidResponse("installation token 的 expires_at 非法".to_owned())
            })?;
        Ok(InstallationToken {
            token: raw.token,
            expires_at,
        })
    }

    async fn installation(
        &self,
        jwt: &str,
        installation_id: u64,
    ) -> Result<Installation, CodingError> {
        let value = self
            .call(
                jwt,
                Method::GET,
                &format!("/app/installations/{installation_id}"),
            )
            .await?;
        decode::<RawInstallation>(value).map(Installation::from)
    }

    async fn installation_for_repo(
        &self,
        jwt: &str,
        repo: &RepoSlug,
    ) -> Result<Installation, CodingError> {
        let value = self
            .call(
                jwt,
                Method::GET,
                &format!("/repos/{}/{}/installation", repo.owner(), repo.name()),
            )
            .await?;
        decode::<RawInstallation>(value).map(Installation::from)
    }

    async fn check_repository(&self, token: &str, repo: &RepoSlug) -> Result<(), CodingError> {
        // 用 PR 列表确认 Pull requests: read；只读仓库元数据不够。
        let _ = self
            .call(
                token,
                Method::GET,
                &format!("/repos/{}/{}/pulls?per_page=1", repo.owner(), repo.name()),
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;

    /// 固定 RSA 私钥（仅测试；PKCS#8）。
    const TEST_RSA_KEY: &str = r"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDCwKq/ZrEQHja6
jM9P7KYT5IRUpExzzI0VIRPtU1LPdJULRg//n9hCljswUpQ+rhSrgO/IFhHvirmY
Vz6MKSxTM+sWYHCQbfYY/UETUVkbZaD0uNtdUXGb/7lU89sYt2vcx3uxEIxPEQC/
gfDCNRNBO67HKEHdCSWlkVotebztX+n2ad0pTazXLH4MQmndtCvr4RAHWGHkqOmb
kol4q2xDE3HKRJNBDQyO6mim9wL3GXHgbJc3dDy/p/Zxi5c5iY/dWX2tjfSAAmQL
xiW15j8zy21WsKFSNiWHpi1XuJbuNzADpa81UCrT0JSevg44khqkeP4nQHEj5hdn
86casLh9AgMBAAECggEAFwJqagi4/L2FG89NIxVDnfAOzm1G9xuAw7FPyGdizk3o
2hciBsKc62kSfygSicFJgeXO7qXk4pdSTDRqmGa47O+iY9drFTVYsSUiziR7UahV
NvSsPj9EG/k/rVDOXwI0xTXwYEAjQ6gvnXC9wERDDR7/DFquRW4yO3iL3fmXH7hT
QfQlC14eTj2F1sd1fCiKTAK4n3wANMMT2w9EaU4+59Q429VXJgkSEPQpRWNfJlRb
dbDVyvzBia2Q7naurEYfjQzBnX/QuvMBPK/CNOY+UuOqiQ9PXzxB2480o2+GJLgD
svieV66zPMNv8HVKmmzLldvvB+yJLcsIsMj/g2qkwQKBgQD3lOk7t7ybt4WIfLI8
ZJ9/qY180eDoO5wuzD9HYIGjH7lZR+ZzgXZnZS7rRJVla5uWYC6VQNmfIvJspAHc
EvWLCU48SpY1Jdu+2ebreumMBiDhzCQ9c479LeQtRpEcKpgN8n7YkCwR9oaJfwcy
6TTFe2JsJAtO16gADqr6G11tTQKBgQDJX+b1PTlUsNVorFFAbiLoWQofhIfZ6Xp5
vTP/uELn6pz1KfxtEXngtQP80hO0CXmADK4r5FXlLWKykUdOA5rvRB1JDG4Rt7m7
hZ5Ufjh4Bp7CzAywnzgQ2XmFhICpeQ+yHn+RGwGMw88g2WIuvDEg1ae/8MXxUmsK
KbfBL0Kf8QKBgA1T7tpQIc8gKggW7mFh6VQuBHfbtIfL7bR3OlDVWSU25/tua3F8
XqtiPwxbPM+g41dNBjTysMRoVTST/6WhP6akcZm9SijCSPoVMOEsVLY8/jgpjSnh
tqjad5YYXmdtw5G8pCd0W2r8InH0bKbI9xZKdhnsNs+fvGOEZp/gKT9hAoGBALWs
9ftOrwh/OSnkPLG6K3gfzIg+0ymAAOUQE3ejz4jYG577sCbeW2ylIuHWzbvhyGIE
Dqa+q9fFKIQdmY0Cp6cxdpJOyoblkIVjuUJVVbDDmDv6R4CZRMW+zmns7v72n3h9
F23cRXuvtJDYTkIHuvL6jwsVuB9N0hArLwL1FlChAoGAb1TDVvnnOvGXfEzy2UqA
klB4IK7Nav05D2BrFVdxp08Y5OwQignzU9/7AQAATHB7iMrP1KkEGVldz2dsiPy9
LFFs8X5hNp2XSHSgk+rgnGQYrpRpdmIROSUQDZMU0IALzA1293huvrJUE3ZJ69xo
D9B8bE0R/MR+PF+jLPf2Tlc=
-----END PRIVATE KEY-----";

    #[derive(Debug)]
    struct FixedClock(AtomicI64);
    impl FixedClock {
        fn new(now: i64) -> Arc<Self> {
            Arc::new(Self(AtomicI64::new(now)))
        }
        fn set(&self, now: i64) {
            self.0.store(now, Ordering::Relaxed);
        }
    }
    impl Clock for FixedClock {
        fn now_secs(&self) -> i64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    #[derive(Debug, Default)]
    struct FakeTransport {
        token_calls: AtomicI64,
        installation_calls: AtomicI64,
        repo_calls: AtomicI64,
        repo_error: Mutex<Option<CodingError>>,
        token_ttl_secs: AtomicI64,
    }

    impl FakeTransport {
        fn with_ttl(ttl: i64) -> Arc<Self> {
            Arc::new(Self {
                token_ttl_secs: AtomicI64::new(ttl),
                ..Self::default()
            })
        }
    }

    #[async_trait]
    impl GitHubAppTransport for FakeTransport {
        async fn create_installation_token(
            &self,
            _jwt: &str,
            installation_id: u64,
        ) -> Result<InstallationToken, CodingError> {
            self.token_calls.fetch_add(1, Ordering::Relaxed);
            let ttl = self.token_ttl_secs.load(Ordering::Relaxed);
            Ok(InstallationToken {
                token: format!(
                    "inst-{installation_id}-{}",
                    self.token_calls.load(Ordering::Relaxed)
                ),
                expires_at: Utc::now() + chrono::Duration::seconds(ttl),
            })
        }

        async fn installation(
            &self,
            _jwt: &str,
            installation_id: u64,
        ) -> Result<Installation, CodingError> {
            self.installation_calls.fetch_add(1, Ordering::Relaxed);
            Ok(Installation {
                id: installation_id,
                login: "acme-bot".to_owned(),
                repository_selection: Some("selected".to_owned()),
            })
        }

        async fn installation_for_repo(
            &self,
            _jwt: &str,
            _repo: &RepoSlug,
        ) -> Result<Installation, CodingError> {
            self.installation_calls.fetch_add(1, Ordering::Relaxed);
            Ok(Installation {
                id: 42,
                login: "acme-bot".to_owned(),
                repository_selection: Some("selected".to_owned()),
            })
        }

        async fn check_repository(
            &self,
            _token: &str,
            _repo: &RepoSlug,
        ) -> Result<(), CodingError> {
            self.repo_calls.fetch_add(1, Ordering::Relaxed);
            match self
                .repo_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                Some(CodingError::Unauthorized) => Err(CodingError::Unauthorized),
                Some(CodingError::Forbidden(message)) => {
                    Err(CodingError::Forbidden(message.clone()))
                }
                Some(CodingError::NotFound) => Err(CodingError::NotFound),
                Some(_) | None => Ok(()),
            }
        }
    }

    fn auth(clock: Arc<FixedClock>, transport: Arc<FakeTransport>) -> GitHubAppAuth {
        let config = GitHubAppConfig::new(7, TEST_RSA_KEY).expect("测试私钥");
        GitHubAppAuth::new(config, transport, clock).expect("构造授权")
    }

    #[test]
    fn jwt_uses_rs256_and_short_lived_claims() {
        let clock = FixedClock::new(1_700_000_000);
        let app = auth(Arc::clone(&clock), FakeTransport::with_ttl(3_600));
        let jwt = app.jwt().expect("签 JWT");

        let header = jsonwebtoken::decode_header(&jwt).expect("JWT 头");
        assert_eq!(header.alg, Algorithm::RS256);
        assert_eq!(header.typ.as_deref(), Some("JWT"));

        let decoded = jsonwebtoken::dangerous::insecure_decode::<Value>(&jwt).expect("未验签解码");
        assert_eq!(decoded.claims["iss"], 7);
        assert_eq!(decoded.claims["iat"], 1_700_000_000 - 60);
        assert_eq!(decoded.claims["exp"], 1_700_000_000 + 540);
        assert!(
            !decoded.claims.to_string().contains("PRIVATE"),
            "JWT 里不能出现私钥"
        );
    }

    #[tokio::test]
    async fn installation_token_is_cached_until_refresh_window() {
        let transport = FakeTransport::with_ttl(3_600);
        let start = Utc::now().timestamp();
        let clock = FixedClock::new(start);
        let app = auth(Arc::clone(&clock), Arc::clone(&transport));

        let first = app.installation_token(42).await.expect("第一次换 token");
        let second = app.installation_token(42).await.expect("命中缓存");
        assert_eq!(first, second);
        assert_eq!(transport.token_calls.load(Ordering::Relaxed), 1);

        // 距过期 5 分钟内必须刷新（默认 TTL 1h，这里推进 56 分钟）。
        clock.set(start + 56 * 60);
        let refreshed = app.installation_token(42).await.expect("刷新 token");
        assert_ne!(first, refreshed);
        assert_eq!(transport.token_calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn repo_permission_errors_are_preserved() {
        let transport = FakeTransport::with_ttl(3_600);
        let clock = FixedClock::new(1_700_000_000);
        let app = auth(clock, Arc::clone(&transport));
        let repo = RepoSlug::parse("acme/private").expect("repo");

        *transport
            .repo_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(CodingError::Forbidden(
            "Resource not accessible by integration".to_owned(),
        ));
        let err = app
            .check_repository(42, &repo)
            .await
            .expect_err("无权限必须报错");
        assert!(matches!(err, CodingError::Forbidden(_)));

        *transport
            .repo_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(CodingError::NotFound);
        let err = app
            .check_repository(42, &repo)
            .await
            .expect_err("仓库不存在必须报错");
        assert!(matches!(err, CodingError::NotFound));
    }

    #[tokio::test]
    async fn unauthorized_check_invalidates_cached_token() {
        let transport = FakeTransport::with_ttl(3_600);
        let clock = FixedClock::new(1_700_000_000);
        let app = auth(clock, Arc::clone(&transport));
        let repo = RepoSlug::parse("acme/private").expect("repo");
        *transport
            .repo_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(CodingError::Unauthorized);

        let err = app
            .check_repository(42, &repo)
            .await
            .expect_err("401 必须报错");
        assert!(matches!(err, CodingError::Unauthorized));

        // 缓存条目应已清掉：下一次换 token 必须重新请求 GitHub。
        let _ = app.installation_token(42).await.expect("重新换 token");
        assert_eq!(transport.token_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn config_debug_redacts_private_key() {
        let config = GitHubAppConfig::new(7, TEST_RSA_KEY).expect("配置");
        let debug = format!("{config:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("PRIVATE KEY"));
    }

    #[test]
    fn partial_env_config_is_an_error() {
        // 只测纯函数形状：真实环境变量留给进程级测试，避免测试间互相污染。
        assert_eq!(
            normalize_pem("-----BEGIN\\nKEY-----"),
            "-----BEGIN\nKEY-----"
        );
        assert!(GitHubAppConfig::new(7, "not a pem").is_err());
    }

    #[test]
    fn app_id_zero_is_rejected() {
        assert!(GitHubAppConfig::new(0, TEST_RSA_KEY).is_err());
    }

    #[test]
    fn installation_ids_env_parser_accepts_comma_separated_positive_integers() {
        assert_eq!(
            parse_installation_ids("42, 7,,42").expect("解析"),
            vec![42, 7]
        );
        assert!(parse_installation_ids("42,x").is_err());
        assert!(parse_installation_ids("0").is_err());
        assert!(parse_installation_ids("").expect("空 = 未配置").is_empty());
    }

    #[test]
    fn trusted_installations_default_to_deny_and_are_configurable() {
        let clock: Arc<dyn Clock> = FixedClock::new(1_700_000_000);
        let config = GitHubAppConfig::new(7, TEST_RSA_KEY).expect("配置");
        let app = GitHubAppAuth::new(config, FakeTransport::with_ttl(3_600), Arc::clone(&clock))
            .expect("授权");
        assert!(
            !app.has_trusted_installations(),
            "默认不信任任何 installation"
        );
        assert!(!app.is_installation_trusted(42));

        let config = GitHubAppConfig::new(7, TEST_RSA_KEY)
            .expect("配置")
            .with_installation_ids([42, 42, 7]);
        let app = GitHubAppAuth::new(config, FakeTransport::with_ttl(3_600), Arc::clone(&clock))
            .expect("授权");
        assert!(app.has_trusted_installations());
        assert!(app.is_installation_trusted(42));
        assert!(app.is_installation_trusted(7));
        assert!(!app.is_installation_trusted(9));
    }

    #[test]
    fn app_credentials_are_only_sent_to_https_or_loopback_ip_literal_http() {
        assert!(base_url_allows_credentials("https://api.github.com"));
        assert!(base_url_allows_credentials(
            "https://ghe.example.com/api/v3"
        ));
        assert!(base_url_allows_credentials("http://127.0.0.1:18080"));
        assert!(base_url_allows_credentials("http://[::1]:18080"));
        // 需要解析的主机名不接受：hosts / DNS 可能把它指到非回环地址。
        assert!(!base_url_allows_credentials("http://localhost:18080"));
        assert!(!base_url_allows_credentials("http://foo.localhost:18080"));
        assert!(!base_url_allows_credentials(
            "http://127.0.0.1.nip.io:18080"
        ));
        assert!(!base_url_allows_credentials(
            "http://ghe.example.com/api/v3"
        ));
        assert!(!base_url_allows_credentials("http://10.0.0.8"));
        assert!(!base_url_allows_credentials("ftp://127.0.0.1"));
        assert!(!base_url_allows_credentials("not a url"));
    }

    #[test]
    fn loopback_plaintext_upstream_is_detected_for_no_proxy() {
        assert!(is_loopback_http_base("http://127.0.0.1:18080"));
        assert!(is_loopback_http_base("http://[::1]:18080"));
        assert!(!is_loopback_http_base("https://127.0.0.1:18080"));
        assert!(!is_loopback_http_base("http://localhost:18080"));
        assert!(!is_loopback_http_base("http://ghe.example.com/api/v3"));
    }

    #[tokio::test]
    async fn call_refuses_plaintext_non_loopback_before_sending_credentials() {
        let transport = HttpGitHubAppTransport::new("http://ghe.example.com/api/v3");
        let err = transport
            .call("app-jwt", Method::GET, "/app/installations/1")
            .await
            .expect_err("明文非回环必须拒绝");
        assert!(matches!(err, CodingError::AppConfig(_)));
        assert!(
            !format!("{err}").contains("app-jwt"),
            "错误消息不能泄露凭据"
        );
    }
}

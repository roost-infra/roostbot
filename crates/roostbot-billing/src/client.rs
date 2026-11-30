//! Console 服务间客户端（HMAC）。
//!
//! 只做客户端：不发本地账本、不算钱。端点与 Console 兼容层一致：
//!
//! - [`ConsoleClient::validate`] → `POST /api/auth/validate`（回合前额度门禁）；
//! - [`ConsoleClient::capability`] → `GET /api/auth/billing/leases/capability`；
//! - [`ConsoleClient::acquire_lease`] → `POST /api/auth/billing/leases/acquire`；
//! - [`ConsoleClient::release_lease`] → `POST /api/auth/billing/leases/release`；
//! - [`ConsoleClient::resolve_org`] → `POST /internal/v1/orgs/resolve-user`。
//!
//! ## 失败策略由调用方决定
//!
//! 本客户端只把 Console 的回答翻译成类型与[错误分类](ConsoleError)，不内置
//! admission / lease 策略：#192 规定 admission 失败要 **fail closed**（拒绝 429 /
//! 服务不可用 503），mid-run 续租可以 fail open。那是 agent 中间件的决定。
//!
//! ## OSS 模式
//!
//! [`ConsoleClient::from_env`] 在三个环境变量全空时返回一个“未配置”的客户端：
//! 它一次网络请求都不发，所有调用返回 [`ConsoleError::Unconfigured`]。调用方
//! 应把 OSS 模式当正常模式，把 `Unconfigured` 映射成 503 而不是静默成功。

use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method, header};
use reqwest::Url;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::{ConfigError, ConsoleConfig};
use crate::error::{ConsoleError, ConsoleErrorBody};
use crate::sign::{USER_ID_HEADER, fresh_nonce, unix_timestamp};
use crate::types::{
    LeaseCapability, LeaseRequest, LeaseVerdict, Org, ReleaseOutcome, ReleaseRequest,
    ValidateRequest, ValidateResponse,
};

/// `POST /api/auth/validate`（Console 兼容路径）。
pub const VALIDATE_PATH: &str = "/api/auth/validate";
/// `GET /api/auth/billing/leases/capability`。
pub const CAPABILITY_PATH: &str = "/api/auth/billing/leases/capability";
/// `POST /api/auth/billing/leases/acquire`。
pub const ACQUIRE_PATH: &str = "/api/auth/billing/leases/acquire";
/// `POST /api/auth/billing/leases/release`。
pub const RELEASE_PATH: &str = "/api/auth/billing/leases/release";
/// `POST /internal/v1/orgs/resolve-user`。
pub const RESOLVE_ORG_PATH: &str = "/internal/v1/orgs/resolve-user";
/// 服务间调用超时。交互式门禁宁可快速失败让调用方重试。
pub const CONSOLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Console 服务间客户端。连接池只建一次；`Clone` 共享同一个 [`reqwest::Client`]。
#[derive(Debug, Clone)]
pub struct ConsoleClient {
    config: Option<ConsoleConfig>,
    http: Result<reqwest::Client, String>,
}

impl ConsoleClient {
    /// 用显式配置构造。
    #[must_use]
    pub fn new(config: ConsoleConfig) -> Self {
        Self {
            config: Some(config),
            http: build_http_client(),
        }
    }

    /// OSS 模式：未配置，所有调用返回 [`ConsoleError::Unconfigured`]。
    #[must_use]
    pub fn oss() -> Self {
        Self {
            config: None,
            http: build_http_client(),
        }
    }

    /// 从 `ROOSTBOT_CONSOLE_*` 环境变量构造：全空 = OSS，部分配置 = 错误。
    pub fn from_env() -> Result<Self, ConfigError> {
        ConsoleConfig::from_env().map(|config| config.map_or_else(Self::oss, Self::new))
    }

    /// 是否配置了 Console。OSS 模式下调用方应跳过所有 Console 调用。
    #[must_use]
    pub const fn is_configured(&self) -> bool {
        self.config.is_some()
    }

    /// 已配置时的只读配置。
    #[must_use]
    pub fn config(&self) -> Option<&ConsoleConfig> {
        self.config.as_ref()
    }

    /// 回合前额度门禁。用户 ID 走 `X-User-Id` 头，不进 body。
    ///
    /// Console 对“没额度”的答案是 200 + `quota.allowed = false`；调用方按 #192
    /// 决定回 429。落 429/503 之前不要调用模型。
    pub async fn validate(
        &self,
        user_id: &str,
        request: &ValidateRequest,
    ) -> Result<ValidateResponse, ConsoleError> {
        let user_id = required_user_id(user_id)?;
        let body = to_json(request)?;
        self.call(Method::POST, VALIDATE_PATH, Some(user_id), Some(body))
            .await
    }

    /// 部署级能力探针（只读，不需要用户）。
    pub async fn capability(&self) -> Result<LeaseCapability, ConsoleError> {
        self.call(Method::GET, CAPABILITY_PATH, None, None).await
    }

    /// spawn_run 前冻结预算。200 + `granted = false` 表示额度不足。
    pub async fn acquire_lease(
        &self,
        request: &LeaseRequest,
    ) -> Result<LeaseVerdict, ConsoleError> {
        let user_id = required_user_id(&request.user_id)?;
        ensure_run_ref(&request.run_ref)?;
        ensure_finite_non_negative(request.spent_credits, "spent_credits")?;
        if let Some(multiplier) = request.rate_multiplier {
            ensure_finite(multiplier, "rate_multiplier")?;
        }
        let body = to_json(request)?;
        self.call(Method::POST, ACQUIRE_PATH, Some(user_id), Some(body))
            .await
    }

    /// run 结束释放并结算。409 表示租约已结算，调用方可用
    /// [`ConsoleError::is_already_settled`] 识别；404 仍按可重试错误返回
    /// （"没有可释放租约"是否当作成功由调用方按自己的幂等策略决定）。
    ///
    /// **没有任何 spend 字段的 release 会退掉整个冻结额度**（Console 兼容层
    /// 语义）：拿不到用量时应走 settle_pending，而不是发空 release。
    pub async fn release_lease(
        &self,
        request: &ReleaseRequest,
    ) -> Result<ReleaseOutcome, ConsoleError> {
        let user_id = required_user_id(&request.user_id)?;
        ensure_run_ref(&request.run_ref)?;
        if let Some(spent_usd) = request.spent_usd {
            ensure_finite_non_negative(spent_usd, "spent_usd")?;
        }
        if let Some(spent_credits) = request.spent_credits {
            ensure_finite_non_negative(spent_credits, "spent_credits")?;
        }
        if request.surcharge_minor.is_some_and(|minor| minor < 0) {
            return Err(ConsoleError::InvalidRequest(
                "surcharge_minor 不能为负".to_owned(),
            ));
        }
        let body = to_json(request)?;
        self.call(Method::POST, RELEASE_PATH, Some(user_id), Some(body))
            .await
    }

    /// user → org 映射（只读）。
    pub async fn resolve_org(&self, user_id: &str) -> Result<Org, ConsoleError> {
        let user_id = required_user_id(user_id)?;
        let body = to_json(&ResolveUser { user_id })?;
        self.call(Method::POST, RESOLVE_ORG_PATH, Some(user_id), Some(body))
            .await
    }

    /// 发一次已签名的请求，并把响应翻译成类型或 [`ConsoleError`]。
    async fn call<T>(
        &self,
        method: Method,
        path: &str,
        user_id: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<T, ConsoleError>
    where
        T: DeserializeOwned,
    {
        let config = self.config.as_ref().ok_or(ConsoleError::Unconfigured)?;
        let http = self
            .http
            .as_ref()
            .map_err(|message| ConsoleError::Unavailable(message.clone()))?;
        let url = build_url(config.base_url(), path)?;
        // 签名覆盖客户端实际请求的公开路径（含 `/console-api` 这类部署前缀）。
        let request_uri = url.path().to_owned();
        let body = body.unwrap_or_default();
        let signed = config.signer().signed_headers(
            method.as_str(),
            &request_uri,
            &body,
            unix_timestamp(),
            &fresh_nonce(),
        );

        let mut headers = signed.into_header_map();
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        if let Some(user_id) = user_id {
            headers.insert(USER_ID_HEADER, header_value(user_id, USER_ID_HEADER)?);
        }

        let mut request = http.request(method, url).headers(headers);
        if !body.is_empty() {
            request = request
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )
                .body(body);
        }

        let response = request
            .send()
            .await
            .map_err(|err| ConsoleError::Unavailable(err.to_string()))?;
        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                // 已经拿到非 2xx：状态本身是 Console 的答案，body 读不到也不能
                // 把它退化成“不可达”（否则 409/401/429 的分类全丢）。
                if !status.is_success() {
                    return Err(ConsoleError::Http {
                        status,
                        body: ConsoleErrorBody::default(),
                        retry_after,
                    });
                }
                return Err(ConsoleError::Unavailable(error.to_string()));
            }
        };
        if !status.is_success() {
            return Err(ConsoleError::Http {
                status,
                body: ConsoleErrorBody::parse(&bytes),
                retry_after,
            });
        }
        serde_json::from_slice(&bytes).map_err(|err| {
            let snippet = bounded_snippet(&bytes);
            ConsoleError::InvalidResponse(format!("{err}: {snippet}"))
        })
    }
}

/// `resolve_org` 的请求体。
#[derive(Serialize)]
struct ResolveUser<'a> {
    user_id: &'a str,
}

fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(CONSOLE_TIMEOUT)
        // 签名绑定请求路径，重定向后必然失效；跟随时还可能把签名 / 用户头带到
        // Location 指向的第三方。Console 不重定向，直接不跟。
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("roostbot-billing/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| err.to_string())
}

fn build_url(base_url: &str, path: &str) -> Result<Url, ConsoleError> {
    Url::parse(&format!("{base_url}{path}"))
        .map_err(|err| ConsoleError::InvalidRequest(format!("Console URL 非法：{err}")))
}

fn required_user_id(user_id: &str) -> Result<&str, ConsoleError> {
    if user_id.is_empty() {
        return Err(ConsoleError::InvalidRequest("user_id 不能为空".to_owned()));
    }
    Ok(user_id)
}

fn ensure_run_ref(run_ref: &str) -> Result<(), ConsoleError> {
    if run_ref.is_empty() {
        return Err(ConsoleError::InvalidRequest("run_ref 不能为空".to_owned()));
    }
    Ok(())
}

fn header_value(value: &str, field: &str) -> Result<HeaderValue, ConsoleError> {
    HeaderValue::from_str(value)
        .map_err(|_| ConsoleError::InvalidRequest(format!("{field} 不是合法的 HTTP 头值")))
}

fn to_json<T: Serialize>(value: &T) -> Result<Vec<u8>, ConsoleError> {
    serde_json::to_vec(value)
        .map_err(|err| ConsoleError::InvalidRequest(format!("序列化请求失败：{err}")))
}

fn ensure_finite(value: f64, field: &str) -> Result<(), ConsoleError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(ConsoleError::InvalidRequest(format!(
            "{field} 必须是有限数值"
        )))
    }
}

fn ensure_finite_non_negative(value: f64, field: &str) -> Result<(), ConsoleError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(ConsoleError::InvalidRequest(format!(
            "{field} 必须是有限的非负数"
        )))
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn bounded_snippet(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim()
        .chars()
        .take(200)
        .collect()
}

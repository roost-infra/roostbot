//! 外部账号集成（批次 12a）：微信 / OAuth / 连接应用 / 财报日历。
//!
//! 这一层只做三件事，形状与 `crate::market` 保持一致：
//! 1. **配置驱动**：上游地址与凭据全部来自
//!    `state.settings.integrations`（`ROOSTBOT_<PROVIDER>_*`）；没有 base URL
//!    一律 503 `integration_unconfigured`，绝不返回空数组或假成功；
//! 2. **凭据不落明文**：外部凭据先经 `SecretBox` 封装再进
//!    `integration_accounts`，HTTP 响应只给 `account_ref` 与 `status`；
//! 3. **上游调用有边界**：10s 超时；幂等 GET 失败重试 1 次；429 按
//!    `Retry-After` 记入退避窗口，窗口内不再打上游。
//!
//! 各 provider 的状态机在子模块里，路由文件只负责取参 / 拼响应。

pub mod calendar;
pub mod connected_apps;
pub mod oauth;
pub mod wechat;

use std::sync::OnceLock;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use roostbot_core::ProviderSettings;
use roostbot_store::UpstreamCooldown;
use serde_json::Value;

use crate::error::integration::IntegrationError;
use crate::state::AppState;

/// 上游请求超时。集成接口是交互式的，宁可快速失败让前端重试。
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// 上游 429 没给 `Retry-After` 时的默认退避。
pub const DEFAULT_RETRY_AFTER_SECS: u64 = 10;

/// 共享 HTTP 客户端：连接池只建一次，避免每个请求重新握手。
pub(crate) fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(UPSTREAM_TIMEOUT)
            .user_agent("roostbot-integrations")
            .build()
            .expect("构造 HTTP 客户端失败")
    })
}

/// 一次上游调用的输入。
pub(crate) struct UpstreamRequest<'a> {
    /// 退避窗口的键（`wechat` / `oauth` / `oauth:codex` / `connected-apps` / `calendar`）。
    pub provider: &'static str,
    pub method: Method,
    pub url: String,
    /// JSON 请求体（POST 才有）。
    pub body: Option<Value>,
    /// 部署级 / 用户级凭据：以 `Authorization: Bearer` 发出，永不进响应。
    pub secret: Option<&'a str>,
    /// `X-Client-Id`；不是凭据，可以出现在上游请求头里。
    pub client_id: Option<&'a str>,
    /// 幂等 GET 失败重试 1 次；POST 不重试。
    pub idempotent: bool,
}

/// 上游响应（只保留状态码与 JSON；响应头不参与业务逻辑）。
pub(crate) struct UpstreamResponse {
    pub status: StatusCode,
    pub body: Value,
}

/// 调用上游：退避窗口 → 发送（GET 重试 1 次）→ 429 / 5xx / JSON 映射。
pub(crate) async fn call(
    state: &AppState,
    request: UpstreamRequest<'_>,
) -> Result<UpstreamResponse, IntegrationError> {
    let now = Utc::now();
    if let Some(cooldown) = state.stores.integrations.cooldown(request.provider).await?
        && cooldown.until > now
    {
        let remaining = (cooldown.until - now).num_seconds().max(1);
        return Err(IntegrationError::RateLimited {
            retry_after_secs: u64::try_from(remaining).unwrap_or(cooldown.retry_after_secs),
        });
    }

    let attempts = if request.idempotent { 2 } else { 1 };
    let mut last_failure: Option<String> = None;
    for attempt in 0..attempts {
        match send(&request).await {
            Err(err) => {
                tracing::warn!(
                    provider = %request.provider,
                    error = %err,
                    "集成上游请求失败"
                );
                last_failure = Some("上游不可达或超时".to_owned());
            }
            Ok(response) => {
                let status = response.status();
                if status == StatusCode::TOO_MANY_REQUESTS {
                    let retry_after_secs =
                        retry_after_secs(response.headers()).unwrap_or(DEFAULT_RETRY_AFTER_SECS);
                    record_cooldown(state, request.provider, retry_after_secs).await;
                    return Err(IntegrationError::RateLimited { retry_after_secs });
                }
                if status.is_server_error() {
                    tracing::warn!(
                        provider = %request.provider,
                        %status,
                        "集成上游返回服务端错误"
                    );
                    last_failure = Some(format!("上游返回 {status}"));
                } else {
                    let bytes = response.bytes().await.map_err(|err| {
                        tracing::warn!(provider = %request.provider, error = %err, "读取集成上游响应失败");
                        IntegrationError::UpstreamUnavailable {
                            provider: request.provider,
                            message: "读取上游响应失败".to_owned(),
                        }
                    })?;
                    let body = if bytes.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(&bytes).map_err(|_| {
                            IntegrationError::UpstreamInvalid {
                                provider: request.provider,
                                message: "上游返回的不是 JSON".to_owned(),
                            }
                        })?
                    };
                    return Ok(UpstreamResponse { status, body });
                }
            }
        }
        // 只有幂等 GET 在失败后重试一次；POST 不重放（可能重复创建资源）。
        if attempt + 1 >= attempts {
            break;
        }
    }

    Err(IntegrationError::UpstreamUnavailable {
        provider: request.provider,
        message: last_failure.unwrap_or_else(|| "上游不可达或超时".to_owned()),
    })
}

async fn send(request: &UpstreamRequest<'_>) -> Result<reqwest::Response, reqwest::Error> {
    let mut builder = http_client()
        .request(request.method.clone(), &request.url)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(secret) = request.secret {
        builder = builder.bearer_auth(secret);
    }
    if let Some(client_id) = request.client_id {
        builder = builder.header("x-client-id", client_id);
    }
    if let Some(body) = request.body.clone() {
        builder = builder.json(&body);
    }
    builder.send().await
}

fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

async fn record_cooldown(state: &AppState, provider: &str, retry_after_secs: u64) {
    let seconds = i64::try_from(retry_after_secs).unwrap_or(i64::MAX);
    let until = Utc::now() + chrono::Duration::seconds(seconds);
    let cooldown = UpstreamCooldown {
        provider: provider.to_owned(),
        until,
        retry_after_secs,
    };
    if let Err(err) = state.stores.integrations.set_cooldown(cooldown).await {
        tracing::warn!(provider = %provider, error = %err, "集成退避窗口写入失败");
    }
}

/// 拼上游 URL：`base` 已去掉尾部 `/`，`path` 以 `/` 开头。
pub(crate) fn upstream_url(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

/// 取一个已配置的 provider；没有 base URL → 503。
pub(crate) fn require_configured<'a>(
    settings: &'a ProviderSettings,
    provider: &'static str,
) -> Result<&'a ProviderSettings, IntegrationError> {
    if settings.is_configured() {
        Ok(settings)
    } else {
        Err(IntegrationError::Unconfigured { provider })
    }
}

/// RFC 3339（毫秒，`Z`），与市场代理层的 `as_of` 格式一致。
pub(crate) fn format_time(time: chrono::DateTime<Utc>) -> String {
    use chrono::SecondsFormat;
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_url_joins_without_double_slash() {
        assert_eq!(
            upstream_url("http://127.0.0.1:9", "/wechat/qrcode"),
            "http://127.0.0.1:9/wechat/qrcode"
        );
    }

    #[test]
    fn require_configured_reports_the_provider() {
        let unset = ProviderSettings::default();
        let err = require_configured(&unset, "wechat").expect_err("未配置必须报错");
        assert_eq!(
            err.detail_json(),
            serde_json::json!({"code": "integration_unconfigured", "provider": "wechat"})
        );
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

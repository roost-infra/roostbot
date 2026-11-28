//! 行情 / 新闻代理层的错误。
//!
//! 形状（`docs/contracts/market-data.md`）：
//! - 上游未配置 → **503 `market_unconfigured`**（绝不返回空数组或伪造数据）；
//! - 上游不可达 / 5xx / 返回非 JSON → 502 `upstream_unavailable` / `upstream_invalid`；
//! - 上游限流 → **429 `upstream_rate_limited`**，带 `Retry-After` 响应头；
//! - 上游拒绝（4xx）→ 原状态码 + `upstream_rejected`，让客户端能区分"符号不存在"；
//! - 数据源没有这个接口 → **501** + 稳定 `code`（如 `analyst_data_unavailable`），
//!   这是"诚实的空"：不用空数组冒充"没有数据"。
//!
//! 有可用的过期缓存时，前两类失败**不**走这里：代理层改回 200 + `stale: true`
//! （见 `crate::market::proxy`）。

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

/// 行情代理层可能产生的错误。
#[derive(Debug)]
pub enum MarketError {
    /// 没有配置 `ROOSTBOT_MARKET_BASE_URL`（503）。
    Unconfigured,
    /// 上游不可达 / 超时 / 5xx（502）。
    UpstreamUnavailable { message: String },
    /// 上游返回了 2xx 但不是 JSON（502）。
    UpstreamInvalid { message: String },
    /// 上游 429 且没有 stale 数据可回（429 + `Retry-After`）。
    RateLimited { retry_after_secs: u64 },
    /// 上游 4xx（原状态码透传）。
    UpstreamRejected { status: StatusCode },
    /// 数据源不提供这个接口（501 + 稳定 `code`）。
    SourceUnavailable { code: &'static str, message: String },
    /// 跨模块错误（鉴权 / 存储），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl MarketError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Unconfigured => StatusCode::SERVICE_UNAVAILABLE,
            Self::UpstreamUnavailable { .. } | Self::UpstreamInvalid { .. } => {
                StatusCode::BAD_GATEWAY
            }
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::UpstreamRejected { status } => *status,
            Self::SourceUnavailable { .. } => StatusCode::NOT_IMPLEMENTED,
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::Unconfigured => json!({
                "code": "market_unconfigured",
                "message": "未配置行情上游（ROOSTBOT_MARKET_BASE_URL）",
            }),
            Self::UpstreamUnavailable { message } => json!({
                "code": "upstream_unavailable",
                "message": message,
            }),
            Self::UpstreamInvalid { message } => json!({
                "code": "upstream_invalid",
                "message": message,
            }),
            Self::RateLimited { retry_after_secs } => json!({
                "code": "upstream_rate_limited",
                "retry_after_secs": retry_after_secs,
            }),
            Self::UpstreamRejected { status } => json!({
                "code": "upstream_rejected",
                "upstream_status": status.as_u16(),
            }),
            Self::SourceUnavailable { code, message } => json!({
                "code": code,
                "message": message,
            }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for MarketError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::warn!(status = %status, detail = %detail, "行情代理请求失败");
                }
                let mut response = (status, Json(json!({ "detail": detail }))).into_response();
                if let Self::RateLimited { retry_after_secs } = &other {
                    // 与 ApiError 的背压约定一致：429 必须带 Retry-After。
                    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                        response.headers_mut().insert(header::RETRY_AFTER, value);
                    }
                }
                response
            }
        }
    }
}

impl From<ApiError> for MarketError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

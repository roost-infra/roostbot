//! 外部集成（微信 / OAuth / 连接应用 / 财报日历）的错误。
//!
//! 契约（`docs/batches/batch-12-external-integrations.md` §4）：
//! - 未配置 provider → **503**，`detail` 是对象
//!   `{"code":"integration_unconfigured","provider":"wechat"}`；
//! - 缺签名 / 验签失败 → **401 `invalid_signature`**；
//! - 签名有效但 `state` 不是本次待处理的流程 → **400 `invalid_state`**；
//! - 上游 429 → **429 `upstream_rate_limited`** + `Retry-After`；
//! - 上游不可达 / 5xx / 返回非 JSON → **502**；
//! - 数据源根本没有这个接口 → **501** + 稳定 `code`（如
//!   `earnings_calendar_unavailable`）。
//!
//! 所有 detail 都是对象（与 `MarketError` 一致），前端按 `detail.code` 分支。

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

/// 集成层可能产生的错误。
#[derive(Debug)]
pub enum IntegrationError {
    /// 该 provider 没有部署级配置（503）。
    Unconfigured { provider: &'static str },
    /// 缺签名 / 验签失败 / 回调签名密钥未配置（401）。
    InvalidSignature { message: String },
    /// 签名有效，但不是本次待处理流程的 state（400）。
    InvalidState { message: String },
    /// 请求参数问题（400）。
    BadRequest { code: &'static str, message: String },
    /// 资源不存在（404，例如未知 OAuth provider / 未知连接账号）。
    NotFound { code: &'static str, message: String },
    /// 上游要求退避（429 + `Retry-After`）。
    RateLimited { retry_after_secs: u64 },
    /// 上游不可达 / 5xx（502）。
    UpstreamUnavailable {
        provider: &'static str,
        message: String,
    },
    /// 上游返回了 2xx 但不是可用的 JSON 形状（502）。
    UpstreamInvalid {
        provider: &'static str,
        message: String,
    },
    /// 数据源不提供这个接口（501 + 稳定 `code`）。
    SourceNotAvailable { code: &'static str, message: String },
    /// 跨模块错误（鉴权 / 存储），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl IntegrationError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Unconfigured { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::InvalidSignature { .. } => StatusCode::UNAUTHORIZED,
            Self::InvalidState { .. } | Self::BadRequest { .. } => StatusCode::BAD_REQUEST,
            Self::NotFound { .. } => StatusCode::NOT_FOUND,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::UpstreamUnavailable { .. } | Self::UpstreamInvalid { .. } => {
                StatusCode::BAD_GATEWAY
            }
            Self::SourceNotAvailable { .. } => StatusCode::NOT_IMPLEMENTED,
            Self::Api(err) => err.status(),
        }
    }

    /// 统一 detail 对象。未配置时**只有** code 与 provider（契约逐字符断言）。
    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::Unconfigured { provider } => json!({
                "code": "integration_unconfigured",
                "provider": provider,
            }),
            Self::InvalidSignature { message } => json!({
                "code": "invalid_signature",
                "message": message,
            }),
            Self::InvalidState { message } => json!({
                "code": "invalid_state",
                "message": message,
            }),
            Self::BadRequest { code, message } | Self::NotFound { code, message } => json!({
                "code": code,
                "message": message,
            }),
            Self::RateLimited { retry_after_secs } => json!({
                "code": "upstream_rate_limited",
                "retry_after_secs": retry_after_secs,
            }),
            Self::UpstreamUnavailable { provider, message } => json!({
                "code": "upstream_unavailable",
                "provider": provider,
                "message": message,
            }),
            Self::UpstreamInvalid { provider, message } => json!({
                "code": "upstream_invalid",
                "provider": provider,
                "message": message,
            }),
            Self::SourceNotAvailable { code, message } => json!({
                "code": code,
                "message": message,
            }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for IntegrationError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::warn!(status = %status, detail = %detail, "集成请求失败");
                }
                let mut response = (status, Json(json!({ "detail": detail }))).into_response();
                if let Self::RateLimited { retry_after_secs } = &other
                    && let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string())
                {
                    // 与 ApiError / MarketError 的背压约定一致。
                    response.headers_mut().insert(header::RETRY_AFTER, value);
                }
                response
            }
        }
    }
}

impl From<ApiError> for IntegrationError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<roostbot_store::IntegrationStoreError> for IntegrationError {
    fn from(err: roostbot_store::IntegrationStoreError) -> Self {
        tracing::error!(error = %err, "集成账号存储错误");
        Self::Api(ApiError::Internal("集成账号存储不可用".to_owned()))
    }
}

impl From<roostbot_store::StoreError> for IntegrationError {
    fn from(err: roostbot_store::StoreError) -> Self {
        Self::Api(err.into())
    }
}

impl From<crate::secrets::SecretError> for IntegrationError {
    fn from(err: crate::secrets::SecretError) -> Self {
        tracing::error!(error = %err, "集成凭据封装失败");
        Self::Api(ApiError::Internal("集成凭据存储失败".to_owned()))
    }
}

impl From<roostbot_store::McpStoreError> for IntegrationError {
    fn from(err: roostbot_store::McpStoreError) -> Self {
        tracing::error!(error = %err, "连接器 MCP 存储错误");
        Self::Api(ApiError::Internal("连接器 MCP 存储不可用".to_owned()))
    }
}

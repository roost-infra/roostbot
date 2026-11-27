//! MCP 模块的错误（含 vault）：机器可读码的形状由本模块拥有。
//!
//! 契约见 `docs/contracts/mcp.md`：错误体统一 `{"detail": {...}}`，
//! 404 不区分"不存在"与"无权查看"。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

/// MCP 配置面可能产生的错误。
#[derive(Debug)]
pub enum McpError {
    ServerNotFound(String),
    ServerExists(String),
    SecretNotFound(String),
    SecretExists(String),
    /// 内置服务名不在部署的 `builtin_mcp.json` 清单里（404 `builtin_not_found`）。
    BuiltinNotFound(String),
    TooManyServers {
        limit: usize,
    },
    TooManySecrets {
        limit: usize,
    },
    /// 存储不可用（503 `mcp_store_unavailable`）。
    Unavailable(String),
    /// 参数/配置校验失败（400 + 对象 detail，码由调用方给出）。
    BadRequest(Value),
    /// 依赖未就绪（503 + 对象 detail，如 `sandbox_not_ready`）。
    ServiceUnavailable(Value),
    /// 跨模块错误（数据库 / 鉴权等），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl McpError {
    #[must_use]
    pub fn bad_request(detail: Value) -> Self {
        Self::BadRequest(detail)
    }

    #[must_use]
    pub fn service_unavailable(detail: Value) -> Self {
        Self::ServiceUnavailable(detail)
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::ServerNotFound(_) | Self::SecretNotFound(_) | Self::BuiltinNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            Self::ServerExists(_)
            | Self::SecretExists(_)
            | Self::TooManyServers { .. }
            | Self::TooManySecrets { .. } => StatusCode::CONFLICT,
            Self::Unavailable(_) | Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Api(err) => err.status(),
        }
    }

    /// 错误体的 `detail`，形状与拆分前逐字段一致。
    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::ServerNotFound(name) => json!({ "code": "server_not_found", "name": name }),
            Self::ServerExists(name) => json!({ "code": "server_exists", "name": name }),
            Self::SecretNotFound(name) => json!({ "code": "secret_not_found", "name": name }),
            Self::SecretExists(name) => json!({ "code": "secret_exists", "name": name }),
            Self::BuiltinNotFound(name) => json!({ "code": "builtin_not_found", "name": name }),
            Self::TooManyServers { limit } => {
                json!({ "code": "too_many_servers", "limit": limit })
            }
            Self::TooManySecrets { limit } => {
                json!({ "code": "too_many_secrets", "limit": limit })
            }
            Self::Unavailable(_) => json!({ "code": "mcp_store_unavailable" }),
            Self::BadRequest(detail) | Self::ServiceUnavailable(detail) => detail.clone(),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for McpError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::error!(status = %status, detail = %detail, "MCP 请求失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<roostbot_store::McpStoreError> for McpError {
    fn from(err: roostbot_store::McpStoreError) -> Self {
        use roostbot_store::McpStoreError;
        match err {
            // 契约：不区分"不存在"与"无权查看"，统一 404。
            McpStoreError::ServerNotFound(name) => Self::ServerNotFound(name),
            McpStoreError::ServerExists(name) => Self::ServerExists(name),
            McpStoreError::SecretNotFound(name) => Self::SecretNotFound(name),
            McpStoreError::SecretExists(name) => Self::SecretExists(name),
            McpStoreError::TooManyServers { limit } => Self::TooManyServers { limit },
            McpStoreError::TooManySecrets { limit } => Self::TooManySecrets { limit },
            McpStoreError::Unavailable(message) => Self::Unavailable(message),
        }
    }
}

impl From<ApiError> for McpError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

/// 混合返回的 handler 可以把模块错误交给统一出口（`ApiError`）。
impl From<McpError> for ApiError {
    fn from(err: McpError) -> Self {
        match err {
            McpError::Api(err) => err,
            McpError::ServerNotFound(name) => {
                Self::not_found_with(json!({ "code": "server_not_found", "name": name }))
            }
            McpError::ServerExists(name) => {
                Self::conflict_with(json!({ "code": "server_exists", "name": name }))
            }
            McpError::SecretNotFound(name) => {
                Self::not_found_with(json!({ "code": "secret_not_found", "name": name }))
            }
            McpError::SecretExists(name) => {
                Self::conflict_with(json!({ "code": "secret_exists", "name": name }))
            }
            McpError::BuiltinNotFound(name) => {
                Self::not_found_with(json!({ "code": "builtin_not_found", "name": name }))
            }
            McpError::TooManyServers { limit } => {
                Self::conflict_with(json!({ "code": "too_many_servers", "limit": limit }))
            }
            McpError::TooManySecrets { limit } => {
                Self::conflict_with(json!({ "code": "too_many_secrets", "limit": limit }))
            }
            McpError::Unavailable(message) => {
                tracing::error!(error = %message, "MCP 存储不可用");
                Self::service_unavailable_with(json!({ "code": "mcp_store_unavailable" }))
            }
            McpError::BadRequest(detail) => Self::bad_request_with(detail),
            McpError::ServiceUnavailable(detail) => Self::service_unavailable_with(detail),
        }
    }
}

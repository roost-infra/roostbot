//! 错误映射。
//!
//! **形状是契约**：FastAPI 默认返回 `{"detail": "…"}`，前端按这个解析。
//! 所以这里固定输出同名结构，不做 RFC 7807 那套。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    ServiceUnavailable(String),
    NotImplemented(String),
    Internal(String),
}

impl ApiError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::BadRequest(d)
            | Self::Unauthorized(d)
            | Self::Forbidden(d)
            | Self::NotFound(d)
            | Self::Conflict(d)
            | Self::ServiceUnavailable(d)
            | Self::NotImplemented(d)
            | Self::Internal(d) => d,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            tracing::error!(status = %status, detail = self.detail(), "请求失败");
        }
        (status, Json(json!({ "detail": self.detail() }))).into_response()
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.status(), self.detail())
    }
}

impl std::error::Error for ApiError {}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        // 唯一冲突翻译成 409：这是"准入权威在索引"的直接体现。
        if let sqlx::Error::Database(db) = &err
            && db.code().as_deref() == Some("23505")
        {
            return Self::Conflict("资源已存在或在处理中".to_owned());
        }
        tracing::error!(error = %err, "数据库错误");
        Self::Internal("数据库错误".to_owned())
    }
}

impl From<roostbot_core::CoreError> for ApiError {
    fn from(err: roostbot_core::CoreError) -> Self {
        use roostbot_core::CoreError;
        match err {
            CoreError::NotFound(_) => Self::NotFound(err.to_string()),
            CoreError::Conflict(_) => Self::Conflict(err.to_string()),
            CoreError::Invalid(_) | CoreError::Config { .. } | CoreError::MissingConfig(_) => {
                Self::BadRequest(err.to_string())
            }
            CoreError::Unsupported(_) => Self::NotImplemented(err.to_string()),
        }
    }
}

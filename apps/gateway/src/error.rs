//! 网关的内部 API 错误。**形状固定**：`{"code": "...", "message": "..."}`。
//!
//! 内部 API 不服务浏览器，所以不像 `roostbot-api` 那样包 `detail`；但也保留
//! 机器可读的 `code`，让 api 的日志与测试能区分"没带令牌"和"网关连不上库"。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug)]
pub enum GatewayError {
    /// 请求体不合法（缺 user_id / subject 不唯一 / id 不是 UUID）。
    BadRequest { code: &'static str, message: String },
    /// 服务令牌缺失或不对。
    Unauthorized,
    /// 令牌正确，但资源不属于这个用户。
    Forbidden,
    /// bot / 工作区不存在（或属于别人——不区分，避免探测）。
    NotFound { code: &'static str },
    /// 读库失败。网关是权威，读不到就不签发。
    Unavailable { message: String },
}

impl GatewayError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadRequest { code, .. } | Self::NotFound { code } => code,
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::Unavailable { .. } => "store_unavailable",
        }
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::BadRequest { .. } => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound { .. } => StatusCode::NOT_FOUND,
            Self::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
        };
        let message = match &self {
            Self::BadRequest { message, .. } | Self::Unavailable { message } => message.clone(),
            Self::Unauthorized => "缺少或错误的内部服务令牌".to_owned(),
            Self::Forbidden => "资源不属于该用户".to_owned(),
            Self::NotFound { code } => (*code).to_owned(),
        };
        (
            status,
            Json(json!({ "code": self.code(), "message": message })),
        )
            .into_response()
    }
}

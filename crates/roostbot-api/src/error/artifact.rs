//! 制品模块的错误：响应形状由本模块拥有，不再挤进 [`crate::error::ApiError`]。
//!
//! 契约形状（见 `docs/contracts/artifacts.md`）：
//! - 制品不存在 → 404 `artifact_not_found`（不区分"不存在"与"无权查看"）；
//! - 评论不存在 → 404 字符串 detail；
//! - 非作者改删评论 → 403 `artifact_forbidden`；
//! - 目录制品超过上限 → 400 `artifact_too_large`；路径非法 → 400 `invalid_path`。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

/// 制品 HTTP 面可能产生的错误。
#[derive(Debug)]
pub enum ArtifactError {
    /// 参数非法（400，字符串 detail）。
    BadRequest(String),
    /// 制品不存在（404 `artifact_not_found`）。
    NotFound(String),
    /// 评论不存在（404，字符串 detail）。
    CommentNotFound,
    /// 无权修改该制品/评论（403 `artifact_forbidden`）。
    Forbidden,
    /// 目录制品超过上限（400 `artifact_too_large`）。
    TooLarge { reason: &'static str },
    /// 制品路径非法/不存在（400 `invalid_path`）。
    InvalidPath(String),
    /// 服务端内部错误（500）。
    Internal(String),
    /// 跨模块错误（存储 / 数据库 / 鉴权），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl ArtifactError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) | Self::TooLarge { .. } | Self::InvalidPath(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::NotFound(_) | Self::CommentNotFound => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Api(err) => err.status(),
        }
    }

    /// 错误体的 `detail`，形状与拆分前逐字段一致。
    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::BadRequest(message) | Self::Internal(message) => Value::String(message.clone()),
            Self::NotFound(artifact_id) => json!({
                "code": "artifact_not_found",
                "artifact_id": artifact_id,
            }),
            Self::CommentNotFound => json!("评论不存在"),
            Self::Forbidden => json!({ "code": "artifact_forbidden" }),
            Self::TooLarge { reason } => json!({
                "code": "artifact_too_large",
                "reason": reason,
            }),
            Self::InvalidPath(reason) => json!({
                "code": "invalid_path",
                "reason": reason,
            }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for ArtifactError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::error!(status = %status, detail = %detail, "制品请求失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<ApiError> for ArtifactError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<roostbot_store::StoreError> for ArtifactError {
    fn from(err: roostbot_store::StoreError) -> Self {
        match err {
            roostbot_store::StoreError::ArtifactNotFound(artifact_id) => {
                Self::NotFound(artifact_id.to_string())
            }
            other => Self::Api(other.into()),
        }
    }
}

/// 混合返回的 handler 可以把模块错误交给统一出口（`ApiError`）。
impl From<ArtifactError> for ApiError {
    fn from(err: ArtifactError) -> Self {
        match err {
            ArtifactError::Api(err) => err,
            ArtifactError::BadRequest(message) => Self::BadRequest(message),
            ArtifactError::NotFound(artifact_id) => Self::not_found_with(json!({
                "code": "artifact_not_found",
                "artifact_id": artifact_id,
            })),
            ArtifactError::CommentNotFound => Self::NotFound("评论不存在".to_owned()),
            ArtifactError::Forbidden => {
                Self::forbidden_with(json!({ "code": "artifact_forbidden" }))
            }
            ArtifactError::TooLarge { reason } => Self::bad_request_with(json!({
                "code": "artifact_too_large",
                "reason": reason,
            })),
            ArtifactError::InvalidPath(reason) => Self::bad_request_with(json!({
                "code": "invalid_path",
                "reason": reason,
            })),
            ArtifactError::Internal(message) => Self::Internal(message),
        }
    }
}

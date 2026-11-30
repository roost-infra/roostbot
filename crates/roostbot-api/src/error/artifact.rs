//! 制品模块的错误：响应形状由本模块拥有，不再挤进 [`crate::error::ApiError`]。
//!
//! 契约形状（见 `docs/contracts/artifacts.md`）：
//! - 制品不存在 → 404 `artifact_not_found`（不区分"不存在"与"无权查看"）；
//! - 评论不存在 → 404 字符串 detail；
//! - 非作者改删评论 → 403 `artifact_forbidden`；
//! - 目录制品超过上限 → 400 `artifact_too_large`；路径非法 → 400 `invalid_path`；
//! - 批次 4b：线程/用户不存在 → 404 `thread_not_found` / `user_not_found`；
//!   授权只能只读 → 400 `grant_read_only`；游标非法 → 400 `invalid_after`。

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
    /// 队列所属线程不存在或不属于调用方（404 `thread_not_found`，不泄露存在性）。
    ThreadNotFound,
    /// 授权目标用户不存在（404 `user_not_found`）。
    UserNotFound(String),
    /// 授权请求了只读以外的权限（400 `grant_read_only`）。
    GrantReadOnly,
    /// 授权有效期不在允许区间（400 `grant_expiry_invalid`）。
    GrantExpiry,
    /// `queued-comments?after=` 不是合法 RFC 3339（400 `invalid_after`）。
    InvalidAfter,
    /// 评论锚点不合法（400 `invalid_anchor`，issue #198）。
    InvalidAnchor(roostbot_store::AnchorError),
    /// 投递去向不合法（400 `invalid_delivery`）：客户端只能给 `note` / `queued`，
    /// `sent` 由服务端在注入后置位。
    InvalidDelivery,
    /// 目标线程存在但不可用作评论目标（409 `destination_unavailable`）：
    /// 已删除、跨用户，或不在该制品工作区 / 调用方 Home。issue #239。
    DestinationUnavailable,
    /// 服务端内部错误（500）。
    Internal(String),
    /// 跨模块错误（存储 / 数据库 / 鉴权），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl ArtifactError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_)
            | Self::TooLarge { .. }
            | Self::InvalidPath(_)
            | Self::GrantReadOnly
            | Self::GrantExpiry
            | Self::InvalidAfter
            | Self::InvalidAnchor(_)
            | Self::InvalidDelivery => StatusCode::BAD_REQUEST,
            Self::DestinationUnavailable => StatusCode::CONFLICT,
            Self::NotFound(_)
            | Self::CommentNotFound
            | Self::ThreadNotFound
            | Self::UserNotFound(_) => StatusCode::NOT_FOUND,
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
            Self::ThreadNotFound => json!({ "code": "thread_not_found" }),
            Self::DestinationUnavailable => json!({ "code": "destination_unavailable" }),
            Self::UserNotFound(user_id) => json!({
                "code": "user_not_found",
                "user_id": user_id,
            }),
            Self::GrantReadOnly => json!({ "code": "grant_read_only" }),
            Self::GrantExpiry => json!({ "code": "grant_expiry_invalid" }),
            Self::InvalidAfter => json!({ "code": "invalid_after" }),
            Self::InvalidAnchor(err) => json!({
                "code": err.code,
                "reason": err.reason,
            }),
            Self::InvalidDelivery => json!({
                "code": "invalid_delivery",
                "allowed": ["note", "queued"],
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
            ArtifactError::ThreadNotFound => {
                Self::not_found_with(json!({ "code": "thread_not_found" }))
            }
            ArtifactError::UserNotFound(user_id) => Self::not_found_with(json!({
                "code": "user_not_found",
                "user_id": user_id,
            })),
            ArtifactError::GrantReadOnly => {
                Self::bad_request_with(json!({ "code": "grant_read_only" }))
            }
            ArtifactError::GrantExpiry => {
                Self::bad_request_with(json!({ "code": "grant_expiry_invalid" }))
            }
            ArtifactError::InvalidAfter => {
                Self::bad_request_with(json!({ "code": "invalid_after" }))
            }
            ArtifactError::InvalidAnchor(err) => Self::bad_request_with(json!({
                "code": err.code,
                "reason": err.reason,
            })),
            ArtifactError::InvalidDelivery => Self::bad_request_with(json!({
                "code": "invalid_delivery",
                "allowed": ["note", "queued"],
            })),
            ArtifactError::DestinationUnavailable => {
                Self::conflict_with(json!({ "code": "destination_unavailable" }))
            }
            ArtifactError::Internal(message) => Self::Internal(message),
        }
    }
}

//! 多智能体模块的错误：响应形状由本模块拥有，不挤进 [`crate::error::ApiError`]。
//!
//! 契约约定（`docs/batches/batch-06-multi-agent.md`）：
//! - bot / room / invite 不存在 → 404 + 对象 detail（`bot_not_found` / `room_not_found` /
//!   `dm_invite_not_found`）；
//! - 非房间成员 → **403**（`room_forbidden`，与工作区的"404 不泄露存在性"不同：
//!   房间是可被邀请加入的共享资源）；
//! - 被拉黑 / 未接受 → **403**（`dm_blocked` / `dm_not_accepted`）；
//! - 参数非法 → 400 + 对象 detail。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

#[derive(Debug)]
pub enum BotError {
    /// 400 + 对象 detail（码由调用方给出）。
    BadRequest(Value),
    /// 404 + 对象 detail。
    NotFound(Value),
    /// 403 + 对象 detail。
    Forbidden(Value),
    /// 409 + 对象 detail。
    Conflict(Value),
    /// 503 + 对象 detail。
    Unavailable(Value),
    /// 跨模块错误（数据库 / 鉴权 / 背压），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl BotError {
    #[must_use]
    pub fn bad_request(detail: Value) -> Self {
        Self::BadRequest(detail)
    }

    #[must_use]
    pub fn bot_not_found() -> Self {
        Self::NotFound(json!({ "code": "bot_not_found" }))
    }

    #[must_use]
    pub fn room_not_found() -> Self {
        Self::NotFound(json!({ "code": "room_not_found" }))
    }

    #[must_use]
    pub fn invite_not_found() -> Self {
        Self::NotFound(json!({ "code": "dm_invite_not_found" }))
    }

    #[must_use]
    pub fn room_forbidden() -> Self {
        Self::Forbidden(json!({ "code": "room_forbidden" }))
    }

    #[must_use]
    pub fn dm_blocked() -> Self {
        Self::Forbidden(json!({ "code": "dm_blocked" }))
    }

    #[must_use]
    pub fn dm_not_accepted() -> Self {
        Self::Forbidden(json!({ "code": "dm_not_accepted" }))
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::BadRequest(detail)
            | Self::NotFound(detail)
            | Self::Forbidden(detail)
            | Self::Conflict(detail)
            | Self::Unavailable(detail) => detail.clone(),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for BotError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::error!(status = %status, detail = %detail, "多智能体请求失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<ApiError> for BotError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<crate::admission::AtCapacity> for BotError {
    fn from(capacity: crate::admission::AtCapacity) -> Self {
        Self::Api(capacity.into())
    }
}

impl From<roostbot_store::BotStoreError> for BotError {
    fn from(err: roostbot_store::BotStoreError) -> Self {
        use roostbot_store::BotStoreError;
        match err {
            BotStoreError::NotFound(id) => Self::NotFound(json!({
                "code": "bot_not_found",
                "bot_id": id,
            })),
            BotStoreError::Conflict(_) => {
                // 底层消息只进日志，不回显 SQL 细节。
                tracing::info!(error = %err, "多智能体存储冲突");
                Self::Conflict(json!({ "code": "conflict" }))
            }
            BotStoreError::Unavailable(_) => {
                tracing::error!(error = %err, "bot 存储不可用");
                Self::Unavailable(json!({ "code": "bot_store_unavailable" }))
            }
        }
    }
}

impl From<roostbot_store::StoreError> for BotError {
    fn from(err: roostbot_store::StoreError) -> Self {
        use roostbot_store::StoreError;
        match err {
            StoreError::NotFound(id) => Self::NotFound(json!({
                "code": "thread_not_found",
                "thread_id": id,
            })),
            other => Self::Api(other.into()),
        }
    }
}

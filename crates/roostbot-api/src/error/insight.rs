//! 每日市场洞察的错误。
//!
//! 形状同其它模块：`{"detail": {"code": …, "message": …}}`。
//! 关键取舍：
//! - 正在生成 → **409**，前端据此显示"正在生成"，不会并发再烧一次模型；
//! - 模型调用 / 输出解析失败 → **502**，明确告诉客户端生成失败，绝不回空 JSON；
//! - 存储不可用 → 503；不存在或不是自己的 → 404（同形，不泄露归属）。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::error::ApiError;
use roostbot_store::InsightStoreError;

#[derive(Debug)]
pub enum InsightError {
    NotFound,
    /// 同一用户同一天已有请求在生成。
    InProgress {
        insight_id: String,
    },
    /// 模型调用失败（或模型没有输出文本）。
    GenerationFailed {
        insight_id: String,
        message: String,
    },
    /// 模型输出不是约定的 JSON / 缺关键字段。
    InvalidOutput {
        insight_id: String,
        message: String,
    },
    Store(InsightStoreError),
    /// 跨模块错误（鉴权 / 模型目录）。
    Api(ApiError),
}

impl InsightError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::InProgress { .. } => StatusCode::CONFLICT,
            Self::GenerationFailed { .. } | Self::InvalidOutput { .. } => StatusCode::BAD_GATEWAY,
            Self::Store(InsightStoreError::Unavailable(_)) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Store(InsightStoreError::Conflict(_)) => StatusCode::CONFLICT,
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> serde_json::Value {
        match self {
            Self::NotFound => json!({
                "code": "insight_not_found",
                "message": "洞察不存在",
            }),
            Self::InProgress { insight_id } => json!({
                "code": "insight_generation_in_progress",
                "market_insight_id": insight_id,
                "message": "今日洞察正在生成，请稍后查看",
            }),
            Self::GenerationFailed {
                insight_id,
                message,
            } => json!({
                "code": "insight_generation_failed",
                "market_insight_id": insight_id,
                "message": message,
            }),
            Self::InvalidOutput {
                insight_id,
                message,
            } => json!({
                "code": "insight_invalid_output",
                "market_insight_id": insight_id,
                "message": message,
            }),
            Self::Store(InsightStoreError::Unavailable(reason)) => {
                tracing::error!(error = %reason, "洞察存储不可用");
                json!({
                    "code": "insight_store_unavailable",
                    "message": "洞察存储暂不可用",
                })
            }
            Self::Store(InsightStoreError::Conflict(reason)) => json!({
                "code": "insight_conflict",
                "message": reason,
            }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for InsightError {
    fn into_response(self) -> Response {
        if let Self::Api(err) = self {
            return err.into_response();
        }
        let status = self.status();
        let detail = self.detail_json();
        if status.is_server_error() {
            tracing::warn!(status = %status, detail = %detail, "洞察请求失败");
        }
        (status, Json(json!({ "detail": detail }))).into_response()
    }
}

impl From<ApiError> for InsightError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<InsightStoreError> for InsightError {
    fn from(err: InsightStoreError) -> Self {
        Self::Store(err)
    }
}

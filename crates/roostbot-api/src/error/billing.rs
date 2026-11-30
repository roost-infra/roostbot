//! 计费查询（`GET /api/v1/billing/roost`）的错误。
//!
//! 本模块**只查** `roost-console` 的 validate 接口，不建计费表/订单表、不算账。
//! 因此错误只有两类：
//! - 503 `console_unconfigured`：没有配 `ROOSTBOT_CONSOLE_BASE_URL`。
//!   **绝不**回空账单或 `0`——"没配置"与"账单为零"是两件事；
//! - 502 `console_unavailable`：配了但上游不可达 / 超时。
//!   上游返回的 4xx / 5xx **不算错误**：那是对上游请求的回答，原样透传。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

#[derive(Debug)]
pub enum BillingError {
    /// 503：`ROOSTBOT_CONSOLE_BASE_URL` 未配置。
    Unconfigured,
    /// 502：上游不可达 / 超时 / 读响应失败。
    Unavailable(String),
    /// 跨模块错误（鉴权等）。
    Api(ApiError),
}

impl BillingError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Unconfigured => StatusCode::SERVICE_UNAVAILABLE,
            Self::Unavailable(_) => StatusCode::BAD_GATEWAY,
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::Unconfigured => json!({
                "code": "console_unconfigured",
                "hint": "配置 ROOSTBOT_CONSOLE_BASE_URL 后才能查询计费",
            }),
            Self::Unavailable(_) => json!({ "code": "console_unavailable" }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for BillingError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::warn!(status = %status, detail = %detail, "计费转发失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<ApiError> for BillingError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<BillingError> for ApiError {
    fn from(err: BillingError) -> Self {
        match err {
            BillingError::Api(err) => err,
            BillingError::Unconfigured => Self::service_unavailable_with(json!({
                "code": "console_unconfigured",
                "hint": "配置 ROOSTBOT_CONSOLE_BASE_URL 后才能查询计费",
            })),
            BillingError::Unavailable(message) => {
                tracing::warn!(error = %message, "计费上游不可用");
                Self::Structured {
                    status: StatusCode::BAD_GATEWAY,
                    message: "上游不可用".to_owned(),
                    detail: json!({ "code": "console_unavailable" }),
                }
            }
        }
    }
}

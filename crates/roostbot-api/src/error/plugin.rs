//! 插件控制面（plugins / marketplace / page-plugins）的错误。
//!
//! 形状与契约一致：错误体统一 `{"detail": {...}}`，`detail.code` 是机器可读码。
//! 与 `error/mcp.rs` 同一套做法——模块自己拥有状态码与 detail 形状，
//! `ApiError` 只兜住跨模块错误（数据库 / 鉴权）。
//!
//! 码表（`docs/contracts/plugins.md` §6）：
//! - 400 `invalid_manifest`（带 `field`）/ `invalid_name` / `invalid_enabled` /
//!   `name_mismatch` / `invalid_upload` / `invalid_plugin_id`
//! - 404 `plugin_not_found`
//! - 409 `plugin_exists` / `too_many_plugins`
//! - 413 `upload_too_large`
//! - 501 `upgrade_stream_unsupported`
//! - 503 `plugin_store_unavailable`
//! - 500 `marketplace_invalid` / `marketplace_unreadable`

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;

#[derive(Debug)]
pub enum PluginError {
    /// 404：不区分"不存在"与"不是你的插件"。
    NotFound(String),
    /// 409：同名插件已安装（`unique (user_id, name)`）。
    Exists(String),
    /// 409：单用户插件数达到软上限。
    TooManyPlugins { limit: usize },
    /// 400：清单 schema 非法，`field` 是出网的字段路径（`tools[2].name`）。
    InvalidManifest { field: String, reason: String },
    /// 400：插件名不符合 `[a-z0-9-]{1,64}`。
    InvalidName { name: String },
    /// 400：`PATCH …/enabled` 缺 `enabled` 或不是布尔。
    InvalidEnabled,
    /// 400：路径名与清单里的 `name` 不一致。
    NameMismatch { name: String, path_name: String },
    /// 400：上传信封非法（缺 `filename` / base64 解不开 / 内容不是 UTF-8）。
    InvalidUpload { field: &'static str, reason: String },
    /// 413：解码后的文件超过 2 MiB。
    UploadTooLarge { limit: usize },
    /// 400 + 自定义 detail（页面插件的字段校验等）。
    BadRequest(Value),
    /// 501：路由存在、能力按规格暂缓（`sse-upgrades`）。
    NotImplemented(Value),
    /// 500：本实例自己的静态文件坏了（市场清单不是合法 JSON / 读不了）。
    Internal(Value),
    /// 503：存储不可用。
    Unavailable(String),
    /// 跨模块错误（鉴权 / 数据库）。
    Api(ApiError),
}

impl PluginError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Exists(_) | Self::TooManyPlugins { .. } => StatusCode::CONFLICT,
            Self::InvalidManifest { .. }
            | Self::InvalidName { .. }
            | Self::InvalidEnabled
            | Self::NameMismatch { .. }
            | Self::InvalidUpload { .. }
            | Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::UploadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Self::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::NotFound(name) => json!({ "code": "plugin_not_found", "name": name }),
            Self::Exists(name) => json!({ "code": "plugin_exists", "name": name }),
            Self::TooManyPlugins { limit } => {
                json!({ "code": "too_many_plugins", "limit": limit })
            }
            Self::InvalidManifest { field, reason } => json!({
                "code": "invalid_manifest",
                "field": field,
                "reason": reason,
            }),
            Self::InvalidName { name } => json!({
                "code": "invalid_name",
                "name": name,
                "pattern": roostbot_store::PLUGIN_NAME_PATTERN,
            }),
            Self::InvalidEnabled => json!({
                "code": "invalid_enabled",
                "field": "enabled",
                "message": "enabled 必须是布尔值",
            }),
            Self::NameMismatch { name, path_name } => json!({
                "code": "name_mismatch",
                "name": name,
                "path_name": path_name,
            }),
            Self::InvalidUpload { field, reason } => json!({
                "code": "invalid_upload",
                "field": field,
                "reason": reason,
            }),
            Self::UploadTooLarge { limit } => json!({
                "code": "upload_too_large",
                "limit_bytes": limit,
            }),
            Self::BadRequest(detail) | Self::NotImplemented(detail) | Self::Internal(detail) => {
                detail.clone()
            }
            Self::Unavailable(_) => json!({ "code": "plugin_store_unavailable" }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for PluginError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::error!(status = %status, detail = %detail, "插件请求失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<roostbot_store::PluginStoreError> for PluginError {
    fn from(err: roostbot_store::PluginStoreError) -> Self {
        use roostbot_store::PluginStoreError;
        match err {
            PluginStoreError::NotFound(name) => Self::NotFound(name),
            PluginStoreError::Exists(name) => Self::Exists(name),
            PluginStoreError::TooManyPlugins { limit } => Self::TooManyPlugins { limit },
            PluginStoreError::Unavailable(message) => Self::Unavailable(message),
        }
    }
}

impl From<ApiError> for PluginError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

/// 混合返回的 handler 可以把模块错误交给统一出口（`ApiError`）。
impl From<PluginError> for ApiError {
    fn from(err: PluginError) -> Self {
        match err {
            PluginError::Api(err) => err,
            PluginError::NotFound(name) => {
                Self::not_found_with(json!({ "code": "plugin_not_found", "name": name }))
            }
            PluginError::Exists(name) => {
                Self::conflict_with(json!({ "code": "plugin_exists", "name": name }))
            }
            PluginError::TooManyPlugins { limit } => {
                Self::conflict_with(json!({ "code": "too_many_plugins", "limit": limit }))
            }
            PluginError::InvalidManifest { field, reason } => Self::bad_request_with(json!({
                "code": "invalid_manifest",
                "field": field,
                "reason": reason,
            })),
            PluginError::InvalidName { name } => Self::bad_request_with(json!({
                "code": "invalid_name",
                "name": name,
                "pattern": roostbot_store::PLUGIN_NAME_PATTERN,
            })),
            PluginError::InvalidEnabled => Self::bad_request_with(json!({
                "code": "invalid_enabled",
                "field": "enabled",
                "message": "enabled 必须是布尔值",
            })),
            PluginError::NameMismatch { name, path_name } => Self::bad_request_with(json!({
                "code": "name_mismatch",
                "name": name,
                "path_name": path_name,
            })),
            PluginError::InvalidUpload { field, reason } => Self::bad_request_with(json!({
                "code": "invalid_upload",
                "field": field,
                "reason": reason,
            })),
            PluginError::UploadTooLarge { limit } => Self::payload_too_large_with(json!({
                "code": "upload_too_large",
                "limit_bytes": limit,
            })),
            PluginError::BadRequest(detail) => Self::bad_request_with(detail),
            PluginError::NotImplemented(detail) => Self::not_implemented_with(detail),
            PluginError::Internal(detail) => Self::Structured {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "服务内部错误".to_owned(),
                detail,
            },
            PluginError::Unavailable(message) => {
                tracing::error!(error = %message, "插件存储不可用");
                Self::service_unavailable_with(json!({ "code": "plugin_store_unavailable" }))
            }
        }
    }
}

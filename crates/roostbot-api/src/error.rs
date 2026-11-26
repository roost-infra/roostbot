//! 错误映射。
//!
//! **形状是契约**：FastAPI 默认返回 `{"detail": "…"}`，前端按这个解析。
//! 所以这里固定输出同名结构，不做 RFC 7807 那套。

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    TooManyRequests(String),
    ServiceUnavailable(String),
    NotImplemented(String),
    Internal(String),
    /// 同一线程已有在跑的回合（409 + 对象 form 的 detail）。
    TurnInProgress {
        thread_id: roostbot_core::ThreadId,
    },
    /// 文件路径越界/非法（400 + 对象 form 的 detail）。
    ///
    /// `reason` 只回显**相对路径**与原因，绝不带真实绝对路径
    /// （与 `roostbot-tools` 的 `LocalFs` 一致：宿主路径不泄露给客户端）。
    PathInvalid {
        reason: String,
    },
    /// 写入被沙箱策略禁止（403 + 对象 form 的 detail）。
    WriteDenied,
    /// 目录非空，拒绝删除（409 + 对象 form 的 detail）。
    DirectoryNotEmpty,
    /// 模型不能用于本次请求（400 + 对象 form 的 detail）。
    ModelUnavailable {
        model: String,
        reason: &'static str,
        message: String,
    },
    /// 线程已选过别的模型（409 + 对象 form 的 detail）。换模型 = 新线程。
    ModelImmutable {
        thread_id: roostbot_core::ThreadId,
        current: String,
        requested: String,
    },
    /// 模型校验通过但构造失败（500 + 对象 form 的 detail）。
    ModelInitFailed {
        model: String,
        reason: String,
    },
    /// 制品不存在（404 + 对象 form 的 detail）。
    ArtifactNotFound(String),
    /// 无权修改该制品/评论（403 + 对象 form 的 detail）。
    ArtifactForbidden,
    /// 目录制品超过上限（400 + 对象 form 的 detail）。
    ArtifactTooLarge {
        reason: &'static str,
    },
    /// 制品路径非法/不存在（400 + 对象 form 的 detail）。
    InvalidPath(String),
    /// 语义明确的错误，`detail` 是对象。
    ///
    /// 状态码由下面的构造器固定，handler 只选择"哪一类错误"，不拼数字
    /// （AGENTS.md 第 5 条）。用于 MCP 这类需要在 `detail` 里带 `code` /
    /// `name` / `limit` / `index` 的契约。
    Structured {
        status: StatusCode,
        message: String,
        detail: serde_json::Value,
    },
}

impl ApiError {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_)
            | Self::PathInvalid { .. }
            | Self::ModelUnavailable { .. }
            | Self::ArtifactTooLarge { .. }
            | Self::InvalidPath(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) | Self::WriteDenied | Self::ArtifactForbidden => {
                StatusCode::FORBIDDEN
            }
            Self::NotFound(_) | Self::ArtifactNotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_)
            | Self::TurnInProgress { .. }
            | Self::DirectoryNotEmpty
            | Self::ModelImmutable { .. } => StatusCode::CONFLICT,
            Self::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            Self::Internal(_) | Self::ModelInitFailed { .. } => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Structured { status, .. } => *status,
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
            | Self::TooManyRequests(d)
            | Self::ServiceUnavailable(d)
            | Self::NotImplemented(d)
            | Self::Internal(d)
            | Self::ArtifactNotFound(d)
            | Self::InvalidPath(d) => d,
            Self::TurnInProgress { .. } => "该线程已有在跑的回合",
            Self::PathInvalid { .. } => "路径非法",
            Self::ModelUnavailable { message, .. } | Self::Structured { message, .. } => message,
            Self::ModelImmutable { .. } => "线程的模型不可更改",
            Self::ModelInitFailed { .. } => "模型初始化失败",
            Self::ArtifactForbidden => "无权操作该制品",
            Self::ArtifactTooLarge { reason } => reason,
            Self::WriteDenied => "写入被策略禁止",
            Self::DirectoryNotEmpty => "目录非空",
        }
    }

    /// 错误体的 `detail`。**409/403/路径类错误是对象**，其余是字符串。
    #[must_use]
    pub fn detail_json(&self) -> serde_json::Value {
        match self {
            Self::TurnInProgress { thread_id } => serde_json::json!({
                "code": "turn_in_progress",
                "thread_id": thread_id.to_string(),
                "hint": "等当前回合结束，或改用 /answer 插话",
            }),
            Self::ModelUnavailable {
                model,
                reason,
                message,
            } => serde_json::json!({
                "code": "model_unavailable",
                "model": model,
                "reason": reason,
                "message": message,
            }),
            Self::ModelImmutable {
                thread_id,
                current,
                requested,
            } => serde_json::json!({
                "code": "model_immutable",
                "thread_id": thread_id.to_string(),
                "current": current,
                "requested": requested,
            }),
            Self::ModelInitFailed { model, reason } => serde_json::json!({
                "code": "model_init_failed",
                "model": model,
                "reason": reason,
            }),
            Self::ArtifactNotFound(artifact_id) => serde_json::json!({
                "code": "artifact_not_found",
                "artifact_id": artifact_id,
            }),
            Self::ArtifactForbidden => serde_json::json!({ "code": "artifact_forbidden" }),
            Self::ArtifactTooLarge { reason } => serde_json::json!({
                "code": "artifact_too_large",
                "reason": reason,
            }),
            Self::InvalidPath(reason) => serde_json::json!({
                "code": "invalid_path",
                "reason": reason,
            }),
            Self::PathInvalid { reason } => serde_json::json!({
                "code": "path_invalid",
                "reason": reason,
            }),
            Self::WriteDenied => serde_json::json!({ "code": "write_denied" }),
            Self::DirectoryNotEmpty => serde_json::json!({ "code": "directory_not_empty" }),
            Self::Structured { detail, .. } => detail.clone(),
            other => serde_json::Value::String(other.detail().to_owned()),
        }
    }

    /// 400 + 对象 detail。`message` 只用于日志，不出网。
    #[must_use]
    pub fn bad_request_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::BAD_REQUEST,
            message: "请求参数无效".to_owned(),
            detail,
        }
    }

    /// 404 + 对象 detail。
    #[must_use]
    pub fn not_found_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::NOT_FOUND,
            message: "资源不存在".to_owned(),
            detail,
        }
    }

    /// 409 + 对象 detail。
    #[must_use]
    pub fn conflict_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::CONFLICT,
            message: "资源状态冲突".to_owned(),
            detail,
        }
    }

    /// 403 + 对象 detail（契约 §4 的 `approval_forbidden` 这类码）。
    #[must_use]
    pub fn forbidden_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::FORBIDDEN,
            message: "无权操作该资源".to_owned(),
            detail,
        }
    }

    /// 503 + 对象 detail。
    #[must_use]
    pub fn service_unavailable_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "依赖未就绪".to_owned(),
            detail,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let retry_after = matches!(&self, Self::TooManyRequests(_));
        if status.is_server_error() {
            tracing::error!(status = %status, detail = self.detail(), "请求失败");
        }
        let mut response = (status, Json(json!({ "detail": self.detail_json() }))).into_response();
        // 背压约定：429 必须带 Retry-After，客户端据此退避而不是立刻重试。
        if retry_after {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&crate::admission::RETRY_AFTER_SECS.to_string())
                    .expect("Retry-After 是合法头值"),
            );
        }
        response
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

impl From<crate::admission::AtCapacity> for ApiError {
    fn from(capacity: crate::admission::AtCapacity) -> Self {
        Self::TooManyRequests(format!(
            "{capacity}，请 {} 秒后重试",
            crate::admission::RETRY_AFTER_SECS
        ))
    }
}

impl From<roostbot_store::McpStoreError> for ApiError {
    fn from(err: roostbot_store::McpStoreError) -> Self {
        use roostbot_store::McpStoreError;
        match err {
            // 契约：不区分"不存在"与"无权查看"，统一 404。
            McpStoreError::ServerNotFound(name) => {
                Self::not_found_with(json!({ "code": "server_not_found", "name": name }))
            }
            McpStoreError::ServerExists(name) => {
                Self::conflict_with(json!({ "code": "server_exists", "name": name }))
            }
            McpStoreError::SecretNotFound(name) => {
                Self::not_found_with(json!({ "code": "secret_not_found", "name": name }))
            }
            McpStoreError::SecretExists(name) => {
                Self::conflict_with(json!({ "code": "secret_exists", "name": name }))
            }
            McpStoreError::TooManyServers { limit } => {
                Self::conflict_with(json!({ "code": "too_many_servers", "limit": limit }))
            }
            McpStoreError::Unavailable(message) => {
                tracing::error!(error = %message, "MCP 存储不可用");
                Self::service_unavailable_with(json!({ "code": "mcp_store_unavailable" }))
            }
        }
    }
}

impl From<roostbot_store::StoreError> for ApiError {
    fn from(err: roostbot_store::StoreError) -> Self {
        use roostbot_store::StoreError;
        match err {
            // 契约：不区分"不存在"与"无权查看"，统一 404。
            StoreError::NotFound(_)
            | StoreError::WorkspaceNotFound(_)
            | StoreError::UserNotFound => Self::NotFound(err.to_string()),
            StoreError::ArtifactNotFound(artifact_id) => {
                Self::ArtifactNotFound(artifact_id.to_string())
            }
            StoreError::Conflict(_) => Self::Conflict(err.to_string()),
            StoreError::Unavailable(_) => {
                tracing::error!(error = %err, "线程存储不可用");
                Self::ServiceUnavailable(err.to_string())
            }
        }
    }
}

impl From<roostbot_store::ApprovalStoreError> for ApiError {
    fn from(err: roostbot_store::ApprovalStoreError) -> Self {
        use roostbot_store::ApprovalStoreError;
        match err {
            ApprovalStoreError::NotFound(_) => {
                Self::not_found_with(json!({ "code": "approval_not_found" }))
            }
            // 只有创建路径会撞冲突；作答路径靠 CAS 返回 bool，不会走到这里。
            ApprovalStoreError::Conflict(_) => {
                Self::conflict_with(json!({ "code": "approval_already_decided" }))
            }
            ApprovalStoreError::Unavailable(_) => {
                tracing::error!(error = %err, "审批存储不可用");
                Self::service_unavailable_with(json!({ "code": "approval_store_unavailable" }))
            }
        }
    }
}

/// panic 的统一响应：**只给固定的 500 形状**，panic 内容只进日志。
///
/// 放在最外层 `CatchPanicLayer` 里用（见 `router.rs`）：panic 内容可能包含
/// 用户数据或内部路径，绝不能出现在响应体里。
#[allow(clippy::needless_pass_by_value)] // CatchPanicLayer 的签名要求按值取
pub fn panic_response(err: Box<dyn std::any::Any + Send + 'static>) -> axum::response::Response {
    let detail = err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err.downcast_ref::<&str>().copied())
        .unwrap_or("<non-string panic>");
    tracing::error!(panic = %detail, "请求处理 panic");
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({
            "detail": {"code": "internal", "message": "服务内部错误"}
        })),
    )
        .into_response()
}

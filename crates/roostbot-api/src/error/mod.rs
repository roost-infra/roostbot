//! 错误映射。
//!
//! **形状是契约**：FastAPI 默认返回 `{"detail": "…"}`，前端按这个解析。
//! 所以这里固定输出同名结构，不做 RFC 7807 那套。
//!
//! [`ApiError`] 只保留**跨模块**的变体（参数非法 / 鉴权 / 冲突 / 内部错误等）；
//! 模块自己的错误形状（`artifact_*`、MCP 的机器可读码）由 `error/artifact.rs`
//! 与 `error/mcp.rs` 各自实现 [`axum::response::IntoResponse`]，handler 直接返回
//! 模块错误，不再往这里加变体与三个 match。

pub mod artifact;
pub mod billing;
pub mod bot;
pub mod bot_market;
pub mod computer;
pub mod integration;

pub use computer::ComputerError;
pub mod market;
pub mod mcp;
pub mod plugin;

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
    /// 语义明确的错误，`detail` 是对象。
    ///
    /// 状态码由下面的构造器固定，handler 只选择"哪一类错误"，不拼数字
    /// （AGENTS.md 第 5 条）。用于审批 / 用户这类还没拆模块错误、又需要在
    /// `detail` 里带 `code` 的契约；新模块优先自带错误类型（见
    /// `error/artifact.rs` 与 `error/mcp.rs`）。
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
            Self::BadRequest(_) | Self::PathInvalid { .. } | Self::ModelUnavailable { .. } => {
                StatusCode::BAD_REQUEST
            }
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) | Self::WriteDenied => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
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
            | Self::Internal(d) => d,
            Self::TurnInProgress { .. } => "该线程已有在跑的回合",
            Self::PathInvalid { .. } => "路径非法",
            Self::ModelUnavailable { message, .. } | Self::Structured { message, .. } => message,
            Self::ModelImmutable { .. } => "线程的模型不可更改",
            Self::ModelInitFailed { .. } => "模型初始化失败",
            Self::WriteDenied => "写入被策略禁止",
            Self::DirectoryNotEmpty => "目录非空",
        }
    }

    /// 错误体的 `detail`。
    ///
    /// **每个分支都是对象，且一定带 `message` 字符串**：dsalpha 的
    /// `transport.ts` 只读 `body.detail.message`（没有 message 就退化成
    /// "HTTP error! status: …"），所以字符串变体也包一层 `{"message": "…"}`。
    /// `code` 保持不变，前端仍按码分支。
    #[must_use]
    pub fn detail_json(&self) -> serde_json::Value {
        match self {
            Self::TurnInProgress { thread_id } => serde_json::json!({
                "code": "turn_in_progress",
                "message": "该线程已有在跑的回合",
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
                "message": "线程的模型不可更改",
                "thread_id": thread_id.to_string(),
                "current": current,
                "requested": requested,
            }),
            Self::ModelInitFailed { model, reason } => serde_json::json!({
                "code": "model_init_failed",
                "message": "模型初始化失败",
                "model": model,
                "reason": reason,
            }),
            Self::PathInvalid { reason } => serde_json::json!({
                "code": "path_invalid",
                "message": format!("路径非法: {reason}"),
                "reason": reason,
            }),
            Self::WriteDenied => serde_json::json!({
                "code": "write_denied",
                "message": "写入被策略禁止",
            }),
            Self::DirectoryNotEmpty => serde_json::json!({
                "code": "directory_not_empty",
                "message": "目录非空",
            }),
            Self::Structured {
                message: fallback,
                detail,
                ..
            } => match detail {
                // 调用点写了 message 就尊重它；没写就补本变体的类级说明，
                // 保证 detail.message 一定是非空字符串。
                serde_json::Value::Object(fields) => {
                    let mut fields = fields.clone();
                    fields
                        .entry("message")
                        .or_insert_with(|| serde_json::Value::String(fallback.clone()));
                    serde_json::Value::Object(fields)
                }
                other => serde_json::json!({ "message": fallback, "detail": other }),
            },
            // 字符串变体：包成对象，文案原样进 message（信息量最高）。
            other => serde_json::json!({ "message": other.detail() }),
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

    /// 409 `bot_paused`：bot 已暂停，**不回答**这一轮（批次 6b，对齐 dsalpha）。
    ///
    /// 线程、events、历史仍然可读（`threads stay readable`）：被拒的只有"发送"。
    /// 形状按契约是对象 detail：`{"detail": {"code": "bot_paused", "bot_id": …}}`。
    #[must_use]
    pub fn bot_paused(bot_id: uuid::Uuid) -> Self {
        Self::conflict_with(json!({ "code": "bot_paused", "bot_id": bot_id }))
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

    /// 501 + 对象 detail：路由已存在、功能按规格暂缓（如 `skills/{name}/move`）。
    #[must_use]
    pub fn not_implemented_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::NOT_IMPLEMENTED,
            message: "功能暂缓".to_owned(),
            detail,
        }
    }

    /// 415 + 对象 detail：请求体类型不被接受（如头像只收 png/jpeg）。
    ///
    /// 415 而不是 400：客户端据此知道"换个格式再传"，而不是"参数写错了"。
    #[must_use]
    pub fn unsupported_media_type_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            message: "不支持的媒体类型".to_owned(),
            detail,
        }
    }

    /// 413 + 对象 detail。用于容量型写操作（记忆 / 技能）超限。
    ///
    /// 413 而不是 400：语义是"请求本身合法，但体积超出这个资源的容量"，
    /// 客户端据此给用户"删点旧内容"的提示，而不是以为参数写错了。
    #[must_use]
    pub fn payload_too_large_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: "内容超出容量上限".to_owned(),
            detail,
        }
    }

    /// 422 + 对象 detail。用于"请求格式合法但内容语义无法处理"
    /// （插件清单 / 归档 / 多插件选择）。
    #[must_use]
    pub fn unprocessable_with(detail: serde_json::Value) -> Self {
        Self::Structured {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "内容无法处理".to_owned(),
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

impl From<roostbot_store::ThreadMetaStoreError> for ApiError {
    fn from(err: roostbot_store::ThreadMetaStoreError) -> Self {
        // 目前只有「存储不可用」一种；字段校验（rating / UUID）在 handler 里
        // 先做成 400，不会落到这里。
        tracing::error!(error = %err, "线程元数据存储不可用");
        Self::service_unavailable_with(json!({ "code": "thread_meta_unavailable" }))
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
            StoreError::ArtifactNotFound(artifact_id) => Self::not_found_with(json!({
                "code": "artifact_not_found",
                "artifact_id": artifact_id,
            })),
            StoreError::Conflict(_) => Self::Conflict(err.to_string()),
            StoreError::Unavailable(_) => {
                tracing::error!(error = %err, "线程存储不可用");
                Self::ServiceUnavailable(err.to_string())
            }
        }
    }
}

impl From<roostbot_store::BotStoreError> for ApiError {
    fn from(err: roostbot_store::BotStoreError) -> Self {
        use roostbot_store::BotStoreError;
        match err {
            // 契约：不区分"不存在"与"无权查看"，统一 404。
            BotStoreError::NotFound(id) => Self::not_found_with(json!({
                "code": "bot_not_found",
                "bot_id": id,
            })),
            BotStoreError::Conflict(_) => {
                tracing::info!(error = %err, "多智能体存储冲突");
                Self::conflict_with(json!({ "code": "conflict" }))
            }
            BotStoreError::Unavailable(_) => {
                tracing::error!(error = %err, "bot 存储不可用");
                Self::service_unavailable_with(json!({ "code": "bot_store_unavailable" }))
            }
        }
    }
}

impl From<roostbot_store::AutomationStoreError> for ApiError {
    fn from(err: roostbot_store::AutomationStoreError) -> Self {
        use roostbot_store::AutomationStoreError;
        match err {
            AutomationStoreError::NotFound(_) => {
                Self::not_found_with(json!({ "code": "automation_not_found" }))
            }
            AutomationStoreError::InvalidCron(reason) => Self::bad_request_with(json!({
                "code": "invalid_cron",
                "reason": reason,
                "hint": "支持 m h dom mon dow；字段可用 *、*/n、数字与逗号列表",
            })),
            AutomationStoreError::Unavailable(_) => {
                tracing::error!(error = %err, "自动化存储不可用");
                Self::service_unavailable_with(json!({ "code": "automation_store_unavailable" }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// 每种变体一个样本。**加新变体必须在这里加一行**，否则下面那个
    /// 穷尽 match 编译不过——这就是"遍历每种变体"的机器保证。
    fn every_variant() -> Vec<ApiError> {
        let thread_id = roostbot_core::ThreadId::now();
        vec![
            ApiError::BadRequest("参数不合法".to_owned()),
            ApiError::Unauthorized("缺少令牌".to_owned()),
            ApiError::Forbidden("无权访问".to_owned()),
            ApiError::NotFound("资源不存在".to_owned()),
            ApiError::Conflict("状态冲突".to_owned()),
            ApiError::TooManyRequests("请稍后再试".to_owned()),
            ApiError::ServiceUnavailable("依赖未就绪".to_owned()),
            ApiError::NotImplemented("功能暂缓".to_owned()),
            ApiError::Internal("内部错误".to_owned()),
            ApiError::TurnInProgress { thread_id },
            ApiError::PathInvalid {
                reason: "../etc".to_owned(),
            },
            ApiError::WriteDenied,
            ApiError::DirectoryNotEmpty,
            ApiError::ModelUnavailable {
                model: "premium".to_owned(),
                reason: "locked",
                message: "该模型需要 tier 3".to_owned(),
            },
            ApiError::ModelImmutable {
                thread_id,
                current: "a".to_owned(),
                requested: "b".to_owned(),
            },
            ApiError::ModelInitFailed {
                model: "broken".to_owned(),
                reason: "bad url".to_owned(),
            },
            // detail 里没有 message：构造器必须补上。
            ApiError::conflict_with(serde_json::json!({ "code": "thread_busy" })),
            // 非对象的 detail 也必须补出一个 message。
            ApiError::bad_request_with(serde_json::json!("原始字符串")),
        ]
    }

    #[test]
    fn every_variant_detail_carries_a_message() {
        for error in every_variant() {
            // 穷尽 match：新增变体会让这里编译失败，提醒补样本。
            match &error {
                ApiError::BadRequest(_)
                | ApiError::Unauthorized(_)
                | ApiError::Forbidden(_)
                | ApiError::NotFound(_)
                | ApiError::Conflict(_)
                | ApiError::TooManyRequests(_)
                | ApiError::ServiceUnavailable(_)
                | ApiError::NotImplemented(_)
                | ApiError::Internal(_)
                | ApiError::TurnInProgress { .. }
                | ApiError::PathInvalid { .. }
                | ApiError::WriteDenied
                | ApiError::DirectoryNotEmpty
                | ApiError::ModelUnavailable { .. }
                | ApiError::ModelImmutable { .. }
                | ApiError::ModelInitFailed { .. }
                | ApiError::Structured { .. } => {}
            }
            let detail = error.detail_json();
            let object = detail
                .as_object()
                .unwrap_or_else(|| panic!("detail 必须是对象: {detail}"));
            let message = object
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("detail 必须带字符串 message: {detail}"));
            assert!(!message.trim().is_empty(), "message 不能为空: {detail}");
            // 有 code 的变体必须保留 code（前端按码分支）。
            if let Some(code) = object.get("code") {
                assert!(
                    code.as_str().is_some_and(|code| !code.is_empty()),
                    "code 必须是非空字符串: {detail}"
                );
            }
        }
    }

    #[test]
    fn string_variants_keep_their_text_in_message() {
        let detail = ApiError::BadRequest("cursor 格式不合法".to_owned()).detail_json();
        assert_eq!(detail["message"], "cursor 格式不合法");
        assert!(detail.get("code").is_none(), "字符串变体没有 code");
    }

    #[test]
    fn structured_detail_keeps_its_own_message() {
        let detail = ApiError::conflict_with(serde_json::json!({
            "code": "turn_in_progress",
            "message": "自定义文案",
        }))
        .detail_json();
        assert_eq!(detail["message"], "自定义文案");
        assert_eq!(detail["code"], "turn_in_progress");
    }
}

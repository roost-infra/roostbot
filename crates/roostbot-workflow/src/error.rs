//! workflow 错误：领域层的唯一出口，API 与工具按 [`WorkflowError::code`] 映射。

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkflowError {
    #[error("workflow 定义非法（{code}）：{message}")]
    Validation { code: String, message: String },
    #[error("workflow 不存在: {0}")]
    NotFound(String),
    #[error("workflow 已存在: {0}")]
    AlreadyExists(String),
    #[error("workflow 版本冲突")]
    VersionConflict,
    #[error("workflow run 参数非法: {0}")]
    InvalidParams(String),
    #[error("workflow run 已取消")]
    Cancelled,
    #[error("workflow run 超时")]
    Timeout,
    #[error("dispatch 上限已达 {limit}")]
    DispatchLimit { limit: usize },
    #[error("步骤 {step} 失败: {message}")]
    StepFailed { step: String, message: String },
    /// `required` 步骤失败：**不**受 `fail_fast = false` 的 continue 语义影响，
    /// 必须让整次 run 失败（issue #309）。
    #[error("必需步骤 {step} 失败: {message}")]
    RequiredStepFailed { step: String, message: String },
    #[error("workflow 存储不可用: {0}")]
    Store(String),
    #[error("workflow 内部错误: {0}")]
    Internal(String),
}

impl WorkflowError {
    /// 稳定的机器可读 code（API `detail.code` / 工具错误文案）。
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Validation { code, .. } => match code.as_str() {
                "invalid_name" => "invalid_name",
                "too_large" => "workflow_too_large",
                "too_many_steps" => "too_many_steps",
                "duplicate_step_id" => "duplicate_step_id",
                "unknown_dependency" => "unknown_dependency",
                "cycle" => "workflow_cycle",
                "invalid_step" => "invalid_step",
                "invalid_schema" => "invalid_params_schema",
                _ => "invalid_definition",
            },
            Self::NotFound(_) => "workflow_not_found",
            Self::AlreadyExists(_) => "workflow_exists",
            Self::VersionConflict => "version_conflict",
            Self::InvalidParams(_) => "invalid_params",
            Self::Cancelled => "workflow_cancelled",
            Self::Timeout => "workflow_timeout",
            Self::DispatchLimit { .. } => "dispatch_limit",
            Self::StepFailed { .. } | Self::RequiredStepFailed { .. } => "step_failed",
            Self::Store(_) => "workflow_store_unavailable",
            Self::Internal(_) => "workflow_internal",
        }
    }

    /// 构造定义校验错误。
    #[must_use]
    pub fn validation(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Validation {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<serde_json::Error> for WorkflowError {
    fn from(err: serde_json::Error) -> Self {
        Self::Validation {
            code: "invalid_definition".to_owned(),
            message: err.to_string(),
        }
    }
}

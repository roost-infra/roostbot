//! 领域错误。
//!
//! 约定：**核心层只定义"是什么错"，不定义"回什么 HTTP 状态码"**。
//! 状态码映射在 `roostbot-api` 里做，避免领域层知道传输层的事。

use thiserror::Error;

pub type CoreResult<T> = Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("配置项 {key} 无效: {reason}")]
    Config { key: String, reason: String },

    #[error("配置项 {0} 缺失")]
    MissingConfig(&'static str),

    #[error("参数无效: {0}")]
    Invalid(String),

    #[error("资源不存在: {0}")]
    NotFound(String),

    #[error("状态冲突: {0}")]
    Conflict(String),

    #[error("不支持的操作: {0}")]
    Unsupported(String),
}

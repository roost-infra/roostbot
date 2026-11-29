//! 原生行情数据源的错误。
//!
//! 分类刻意与 `roostbot-api::error::market::MarketError` 对齐，
//! 由 API 层一一翻译（4xx / 429 / 5xx 的可重试性不能混在一起）：
//!
//! - 未知标的 → [`MarketError::NotFound`]（API 404）；
//! - 网络 / 超时 / 上游 5xx → [`MarketError::Upstream`]（API 502）；
//! - 上游 429 → [`MarketError::RateLimited`]（API 429 + `Retry-After`）；
//! - 上游 4xx → [`MarketError::Rejected`]（原状态码）；
//! - 解析失败 / 上游给了 `data: null` → [`MarketError::Invalid`] 或 `NotFound`；
//! - 数据源根本没有这个接口 → [`MarketError::Unavailable`]（API 501 + 稳定 `code`）；
//! - 组合风险对齐后的历史不足 → [`MarketError::InsufficientHistory`]（API 422）。
//!
//! **任何方法都不 panic**：这些错误是模型 / 前端能看到的正常结果。

use thiserror::Error;

/// 原生数据源可能产生的错误。
#[derive(Debug, Clone, Error)]
pub enum MarketError {
    /// 内置映射与搜索都找不到这个标的。
    #[error("未知标的：{symbol}")]
    NotFound { symbol: String },
    /// 网络 / 超时 / 上游 5xx。
    ///
    /// `status` 是上游 HTTP 状态码；连接失败时为 `None`。
    #[error("行情上游不可用：{message}")]
    Upstream {
        status: Option<u16>,
        message: String,
    },
    /// 上游 429。
    #[error("行情上游限流，需要等待 {retry_after_secs} 秒")]
    RateLimited { retry_after_secs: u64 },
    /// 上游响应不是可解析的 JSON，或缺少必要字段。
    #[error("行情上游返回无效数据：{message}")]
    Invalid { message: String },
    /// 上游 4xx（参数非法 / 标的被拒绝）。
    #[error("行情上游拒绝请求（HTTP {status}）")]
    Rejected { status: u16 },
    /// **数据源不提供这个接口**（API 层 → 501 + 稳定 `code`）。
    ///
    /// 这是"诚实的空"：没有稳定的上游数据源就明说不可用，不用空数组冒充
    /// "没有数据"（那等于说"该标的没有分析师覆盖 / 这段时间没有财报"）。
    /// `code` 是对外契约的一部分，改动即破坏性变更。
    #[error("数据源不提供该接口（{code}）：{message}")]
    Unavailable { code: &'static str, message: String },
    /// 组合风险的对齐历史不足（API 层 → 422 + `insufficient_history`）。
    ///
    /// 这是"请求合法，但数据不够算"：重试同一组标的没有意义，前端应提示
    /// 缩短窗口 / 换标的，而不是当成网络错误。
    #[error("历史不足：至少需要 {minimum} 个交易日，实际只有 {available} 个")]
    InsufficientHistory { available: usize, minimum: usize },
}

impl MarketError {
    /// 网络错误的便捷构造。
    #[must_use]
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::Upstream {
            status: None,
            message: message.into(),
        }
    }

    /// 上游给了非 2xx 的便捷构造。
    #[must_use]
    pub fn status(status: u16, message: impl Into<String>) -> Self {
        Self::Upstream {
            status: Some(status),
            message: message.into(),
        }
    }

    /// 这个错误是否值得让调用方稍后重试。
    ///
    /// [`MarketError::Unavailable`] 不在其中：重试同一个不存在的接口没有意义。
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Upstream { .. } | Self::RateLimited { .. } | Self::Invalid { .. }
        )
    }

    /// 429 的等待秒数（其它错误为 `None`）。
    #[must_use]
    pub const fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_secs } => Some(*retry_after_secs),
            _ => None,
        }
    }
}

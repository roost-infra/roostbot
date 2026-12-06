//! SEC 抓取端口：一次 GET，回 JSON 或文本。
//!
//! 实现方在 `roostbot-api`（`sec_tools`）：它带着 SEC 要求的 User-Agent 与限流去取数据。
//! 放在端口层同 [`crate::market`]。

use async_trait::async_trait;
use serde_json::Value;

/// SEC 抓取端口的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecGatewayError {
    /// 网络 / 5xx / 超时。
    #[error("SEC 上游暂时不可用：{message}")]
    Unavailable { message: String },
    /// 404 / ticker 不在 SEC 名单里。
    #[error("SEC 上游没有数据：{message}")]
    NotFound { message: String },
    /// 429。
    #[error("SEC 上游限流（429）")]
    RateLimited { retry_after_secs: u64 },
    /// 回包无法解析。
    #[error("SEC 响应无法解析：{message}")]
    Invalid { message: String },
}

// 翻成 `ToolError` 的实现在消费侧（`roostbot-finance-tools::sec::sec_tool_error`）：
// `ToolError` 是 H 面的类型，端口层不能依赖 H。

/// SEC 抓取端口。实现方只需要 GET 一个 `sec.gov` URL 并回字节 / JSON。
#[async_trait]
pub trait SecGateway: Send + Sync + std::fmt::Debug {
    /// 抓一个 JSON 文档。
    async fn fetch_json(&self, url: &str) -> Result<Value, SecGatewayError>;
    /// 抓一个文本 / HTML 文档。
    async fn fetch_text(&self, url: &str) -> Result<String, SecGatewayError>;
}

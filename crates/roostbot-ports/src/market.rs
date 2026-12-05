//! 行情端口：工具层"要什么"，控制面"怎么取"。
//!
//! 实现方目前在 `roostbot-api`（`market_tools::ProxyGateway` / `NativeGateway`）：
//! 把 [`MarketRequest`] 变成一次代理层 `forward`，再把信封拆成 [`MarketReply`]。
//! 工具因此**不持有 `reqwest`**，缓存 / 退避 / 降级全部复用代理层那一份。
//!
//! 放在端口层（而不是 `roostbot-finance-tools`）的理由：控制面要实现它，
//! 而控制面不该为了让 pack 能编译而依赖 pack 的实现 crate（C → D）。

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 标的类型：个股或指数（决定上游路径段）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MarketKind {
    /// 个股（`AAPL` / `600519.SH` / `0700.HK`）。
    #[default]
    Stocks,
    /// 指数（`GSPC` / `IXIC` / `DJI`；不带 `^` 前缀）。
    Indexes,
}

impl MarketKind {
    /// 上游路径里的段名。
    #[must_use]
    pub const fn path_segment(self) -> &'static str {
        match self {
            Self::Stocks => "stocks",
            Self::Indexes => "indexes",
        }
    }

    /// 中文标签（摘要用）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stocks => "个股",
            Self::Indexes => "指数",
        }
    }

    /// 快照行 / artifact 里的 `asset_class`：前端用它区分"价格"与"点位"
    /// （指数的数字按点打印，不带货币符号）。
    #[must_use]
    pub const fn asset_class(self) -> &'static str {
        match self {
            Self::Stocks => "equity",
            Self::Indexes => "index",
        }
    }
}

/// 一次行情读取。"要什么"由工具层表达；路径、query、TTL 由 `roostbot-api`
/// 的 [`MarketGateway`] 实现决定（复用代理层的缓存键与降级语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketRequest {
    /// 批量快照：`GET /market-data/snapshots/{stocks|indexes}?symbols=…`
    Snapshots {
        kind: MarketKind,
        symbols: Vec<String>,
    },
    /// 日线：`GET /market-data/daily/{stocks|indexes}/{symbol}?from=…&to=…`
    Daily {
        kind: MarketKind,
        symbol: String,
        /// `YYYY-MM-DD`（含）。
        from: Option<String>,
        /// `YYYY-MM-DD`（含）。
        to: Option<String>,
    },
    /// 市场状态：`GET /market-data/market-status`
    MarketStatus,
    /// 公司概览：`GET /market-data/stocks/{symbol}/overview`
    Overview { symbol: String },
    /// 分析师评级与目标价：`GET /market-data/stocks/{symbol}/analyst-data`
    AnalystData { symbol: String },
}

/// 代理层回包（`{data, as_of, stale, source}` 信封拆开后的形状）。
#[derive(Debug, Clone, PartialEq)]
pub struct MarketReply {
    /// 上游原始 `data`（代理层不改形状、不做单位换算）。
    pub data: Value,
    /// 数据时间（RFC 3339，带时区）。代理层保证非空。
    pub as_of: String,
    /// `true` = 上游失败时返回的过期缓存（降级）。
    pub stale: bool,
    /// `upstream` / `cache` / `stale_cache`。
    pub source: String,
}

/// 网关错误：代理层已经把自己的 HTTP 错误翻成了这几类，工具层再翻成
/// 模型能读懂的 `ToolError`（实现在消费侧：`roostbot-finance-tools`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MarketGatewayError {
    /// 本部署没有配置行情上游（能力门禁漏掉了才会看到）。
    #[error("未配置行情上游")]
    Unconfigured,
    /// 上游不可达 / 超时 / 5xx / 返回非 JSON。
    #[error("行情上游暂时不可用：{message}")]
    Unavailable { message: String },
    /// 上游 429。
    #[error("行情上游限流（429）")]
    RateLimited { retry_after_secs: u64 },
    /// 上游 4xx（symbol 不存在、参数不被支持）。
    #[error("行情上游拒绝请求（HTTP {status}）")]
    Rejected { status: u16 },
    /// 代理层 / 上游给了无法解析的响应。
    #[error("行情响应无法解析：{message}")]
    Invalid { message: String },
}

/// 代理层的能力接口。
///
/// 实现方（`roostbot-api::market_tools::ProxyGateway`）只做一件事：把
/// [`MarketRequest`] 变成一次 `market::proxy::forward`，再把信封拆成
/// [`MarketReply`]。工具因此**不持有 `reqwest`**，缓存 / 退避 / 降级全部复用
/// 代理层那一份。
#[async_trait]
pub trait MarketGateway: Send + Sync + std::fmt::Debug {
    /// 读一次行情。
    async fn fetch(&self, request: MarketRequest) -> Result<MarketReply, MarketGatewayError>;
}

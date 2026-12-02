//! 行情 / 公司数据工具：报价（`get_quote`）、日线（`get_daily_prices`）、
//! 市场概览（`get_market_overview`）、公司概览（`get_company_overview`）与
//! 财报摘要（`get_earnings`）。SEC 文件工具在 [`crate::sec`]。
//!
//! ## 为什么是"网关"而不是 reqwest
//!
//! 行情上游（`ROOSTBOT_MARKET_BASE_URL`）的转发、缓存、429 退避、stale 降级
//! 全在 `roostbot-api` 的 `market::proxy::forward` 里（见
//! `docs/contracts/market-data.md`）。这一层不能反向依赖 `roostbot-api`
//! （`roostbot-api` 依赖 `roostbot-tools`），所以这里只定义
//! [`MarketGateway`] 这个**窄接口**：说"要什么数据"，不碰 HTTP、不碰缓存、
//! 不知道 `ROOSTBOT_MARKET_BASE_URL`。实现由 `roostbot-api` 的
//! `market_tools` 模块给出，内部就是一次 `proxy::forward`。
//!
//! ## 能力门禁
//!
//! 上游未配置（`market` 能力为 false）时，`market_tools` **一个都不注册**：
//! 模型不该看见注定 503 的工具。判定点是 [`MarketToolsDeps`]——调用方
//! （`roostbot-api::market_tools::deps`）在能力不可用时传
//! [`MarketToolsDeps::unavailable`]，[`with_market_tools`] 原样返回 registry。
//!
//! ## 返回形状：文本摘要 + artifact
//!
//! `ToolOutput.content` 是模型唯一看得到的字段，所以内容是
//! `{"summary": "…文本摘要…", "artifact": {…结构化数据…}}`：
//!
//! - `summary`：金额、涨跌、数据时间（RFC 3339，带 `Z`，**不给裸 epoch**）；
//! - `artifact`：前端卡片的契约形状（`quote` / `stock_prices` /
//!   `market_overview`，见 `docs/design/market-data.md` 的"artifact 形状 =
//!   前端卡片契约"），保留上游原始行与 `as_of` / `stale` / `source`；
//! - `preview`：摘要里的第一条数据行（前端一行预览）。
//!
//! 这是 dsalpha `response_format="content_and_artifact"` 在只认
//! `content: String` 的工具协议上的落地方式。
//!
//! ## 上游路径（不发明）
//!
//! 路径全部来自 `roostbot-api/src/routes/market_data.rs` 已转发的路由：
//! `/api/v1/market-data/snapshots/{stocks|indexes}`、`/daily/{stocks|indexes}/{symbol}`、
//! `/market-status`。
//!
//! ## 不做什么
//!
//! - `get_market_movers`（涨跌幅榜）：`routes/market_data.rs` 没有转发任何
//!   "涨跌幅榜"路径，上游也没有这个接口——不发明路径，明确不做；
//! - `screen_stocks`（条件筛选）：同样没有上游筛选接口，不做。
//!
//! 两者都不注册，模型因此不会看到"注定 404 / 503"的工具。

pub mod sec;

pub use sec::{
    GET_SEC_FILING_TOOL, GetSecFiling, SecGateway, SecGatewayError, SecToolsDeps, SecToolsError,
    sec_tools, with_sec_tools,
};

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Days, NaiveDate, Utc};
use roostbot_agent::ToolRegistry;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// ---------------------------------------------------------------- 常量

/// 报价工具名。
pub const GET_QUOTE_TOOL: &str = "get_quote";
/// 日线工具名。
pub const GET_DAILY_PRICES_TOOL: &str = "get_daily_prices";
/// 市场概览工具名。
pub const GET_MARKET_OVERVIEW_TOOL: &str = "get_market_overview";
/// 公司概览工具名。
pub const GET_COMPANY_OVERVIEW_TOOL: &str = "get_company_overview";
/// 财报摘要工具名。
pub const GET_EARNINGS_TOOL: &str = "get_earnings";

/// 行情 / 公司数据工具的名字（注册 / 断言共用一处）。
pub const MARKET_TOOL_NAMES: &[&str] = &[
    GET_QUOTE_TOOL,
    GET_DAILY_PRICES_TOOL,
    GET_MARKET_OVERVIEW_TOOL,
    GET_COMPANY_OVERVIEW_TOOL,
    GET_EARNINGS_TOOL,
];

/// 一次报价最多查多少个 symbol。上游自己允许 250，但对模型来说一次查 20 个
/// 已经够用：再多会让摘要与 artifact 都难以阅读，也更容易撞上上游限流。
pub const MAX_QUOTE_SYMBOLS: usize = 20;

/// 日线默认返回多少个交易日。
pub const DEFAULT_DAILY_DAYS: u32 = 30;
/// 日线一次最多返回多少个交易日。上游默认给约 500 根。
pub const MAX_DAILY_DAYS: u32 = 500;
/// 文本摘要里最多列多少根日线；超出的部分只在 artifact 里。
pub const MAX_TEXT_BARS: usize = 60;

/// 概览用的指数篮子：与前端 Dashboard 的默认一组一致
/// （`apps/web/src/lib/quotes/snapshotApi.ts` 的 `DEFAULT_INDEX_SYMBOLS`）。
pub const OVERVIEW_INDEX_SYMBOLS: &[&str] = &["GSPC", "IXIC", "DJI", "RUT", "VIX"];

// ---------------------------------------------------------------- 请求 / 回包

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
/// 模型能读懂的 [`ToolError`]（见 [`tool_error`]）。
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

// ---------------------------------------------------------------- 装配

/// 行情工具的装配依赖。
///
/// 唯一的门禁点：`gateway = None` 表示 `market` 能力不可用（没有配置
/// `ROOSTBOT_MARKET_BASE_URL`），[`with_market_tools`] 不注册任何工具。
#[derive(Clone)]
pub struct MarketToolsDeps {
    gateway: Option<Arc<dyn MarketGateway>>,
}

impl MarketToolsDeps {
    /// 上游可用：注册行情 / 公司数据工具。
    #[must_use]
    pub fn enabled(gateway: Arc<dyn MarketGateway>) -> Self {
        Self {
            gateway: Some(gateway),
        }
    }

    /// 上游未配置：不注册任何行情工具。
    #[must_use]
    pub const fn unavailable() -> Self {
        Self { gateway: None }
    }

    /// 这次装配是否会注册行情工具。
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.gateway.is_some()
    }

    /// 行情网关（middleware 注入 ambient quote 用）。
    #[must_use]
    pub fn gateway(&self) -> Option<Arc<dyn MarketGateway>> {
        self.gateway.clone()
    }
}

impl std::fmt::Debug for MarketToolsDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarketToolsDeps")
            .field("available", &self.is_available())
            .finish()
    }
}

/// 构造行情 / 公司数据工具（上游可用时）。
#[must_use]
pub fn market_tools(gateway: Arc<dyn MarketGateway>) -> Vec<Arc<dyn Tool>> {
    let rpc = Arc::new(MarketRpc { gateway });
    vec![
        Arc::new(GetQuote {
            rpc: Arc::clone(&rpc),
        }),
        Arc::new(GetDailyPrices {
            rpc: Arc::clone(&rpc),
        }),
        Arc::new(GetMarketOverview {
            rpc: Arc::clone(&rpc),
        }),
        Arc::new(GetCompanyOverview {
            rpc: Arc::clone(&rpc),
        }),
        Arc::new(GetEarnings { rpc }),
    ]
}

/// 把行情工具注册进一个 registry。
///
/// **能力门禁**：`deps` 不可用时原样返回 registry（一个工具都不加）。
/// `conversation.rs` 的装配处只调这一行。
#[must_use]
pub fn with_market_tools(registry: ToolRegistry, deps: MarketToolsDeps) -> ToolRegistry {
    let Some(gateway) = deps.gateway else {
        return registry;
    };
    for tool in market_tools(gateway) {
        registry.register(tool);
    }
    registry
}

// ---------------------------------------------------------------- 内部工具上下文

/// 一次调用共享的网关句柄 + 错误翻译。
#[derive(Debug)]
struct MarketRpc {
    gateway: Arc<dyn MarketGateway>,
}

impl MarketRpc {
    async fn fetch(&self, request: MarketRequest) -> Result<MarketReply, ToolError> {
        self.gateway.fetch(request).await.map_err(tool_error)
    }
}

/// 代理层错误 → 模型能读懂的**工具错误**。
///
/// 用 [`ToolError::Coded`] 而不是 [`ToolError::Failed`]：`code` 稳定（`market_*`），
/// 引擎把它作为工具结果回给模型（不是 HTTP 500），模型据此决定"稍后重试 / 换
/// symbol / 别重试"。
fn tool_error(err: MarketGatewayError) -> ToolError {
    match err {
        MarketGatewayError::Unconfigured => ToolError::coded(
            "market_unconfigured",
            "本部署没有配置行情上游（ROOSTBOT_MARKET_BASE_URL），行情工具不可用。",
        ),
        MarketGatewayError::Unavailable { message } => ToolError::coded(
            "market_upstream_unavailable",
            format!("行情上游暂时不可用（{message}）；这是上游故障，不是参数问题，稍后重试即可。"),
        ),
        MarketGatewayError::RateLimited { retry_after_secs } => ToolError::coded(
            "market_upstream_rate_limited",
            format!("行情上游正在限流（HTTP 429），请等待 {retry_after_secs} 秒后再试。"),
        ),
        MarketGatewayError::Rejected { status } => ToolError::coded(
            "market_upstream_rejected",
            format!(
                "行情上游拒绝了这次请求（HTTP {status}）：通常是 symbol 不存在或类型不对\
                 （个股用 stocks、指数用 indexes），换一个 symbol 再试。"
            ),
        ),
        MarketGatewayError::Invalid { message } => ToolError::coded(
            "market_upstream_invalid",
            format!("行情上游返回了无法解析的数据（{message}）。"),
        ),
    }
}

// ---------------------------------------------------------------- 参数

/// `get_quote` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetQuoteArgs {
    /// 标的代码，1–20 个（重复的自动去重）。个股如 `AAPL`、`600519.SH`、`0700.HK`；
    /// 指数如 `GSPC`、`IXIC`（不要带 `^` 前缀）。代码会被转成大写。
    ///
    /// `maxItems` 是**真的会生效**的约束（`tool_args::validate_args` 按 schema 校验），
    /// 不只是给模型看的说明。
    #[schemars(length(max = 20))]
    pub symbols: Vec<String>,
    /// 标的类型：`stocks` = 个股（默认），`indexes` = 指数。
    #[serde(default)]
    pub market: MarketKind,
}

/// `get_daily_prices` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetDailyPricesArgs {
    /// 标的代码（单个）。个股如 `AAPL`、`600519.SH`；指数如 `GSPC`。
    ///
    /// 长度与字符集来自真实约束：`symbol` 会被转成大写后发给上游，逗号/空格/`&`
    /// 会破坏 query，所以在参数层就拒绝（JSON Pointer 指到 `/symbol`）。
    #[schemars(length(min = 1, max = 32), pattern(r"^\s*[A-Za-z0-9._^\-]+\s*$"))]
    pub symbol: String,
    /// 标的类型：`stocks` = 个股（默认），`indexes` = 指数。
    #[serde(default)]
    pub market: MarketKind,
    /// 最近多少个**交易日**（默认 30，最多 500）。给了 `start_date` / `end_date`
    /// 时以日期区间为准，本字段只限制最多返回多少根。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 500))]
    pub days: Option<u32>,
    /// 起始日期 `YYYY-MM-DD`（含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(r"^\d{4}-\d{2}-\d{2}$"))]
    pub start_date: Option<String>,
    /// 结束日期 `YYYY-MM-DD`（含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(r"^\d{4}-\d{2}-\d{2}$"))]
    pub end_date: Option<String>,
}

/// `get_market_overview` 没有参数（指数篮子与市场区域由服务端固定）。
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct GetMarketOverviewArgs {}

// ---------------------------------------------------------------- 工具实现

/// `get_quote`：批量报价快照。
#[derive(Debug)]
pub struct GetQuote {
    rpc: Arc<MarketRpc>,
}

impl GetQuote {
    #[must_use]
    pub fn new(gateway: Arc<dyn MarketGateway>) -> Self {
        Self {
            rpc: Arc::new(MarketRpc { gateway }),
        }
    }
}

#[async_trait]
impl Tool for GetQuote {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetQuoteArgs>(
            GET_QUOTE_TOOL,
            "查一个或多个标的的**实时/最新报价**（价格、涨跌额、涨跌幅、前收、开高低、成交量、报价时间）。\
             只支持已上市、上游认识的代码；一次 1–20 个 symbol。\
             金额带 ISO 4217 货币码（如 245.10 USD），时间带时区。\
             要历史价格用 get_daily_prices，要看大盘指数用 get_market_overview。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        // 先按 schema 校验，再 serde 收窄：`maxItems` 这类约束 serde 不看。
        let spec = <Self as Tool>::spec(self);
        roostbot_tools::tool_args::validate_args(&spec.parameters, &args)
            .map_err(ToolError::from)?;
        let parsed: GetQuoteArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let symbols = normalize_symbols(&parsed.symbols)?;
        let reply = self
            .rpc
            .fetch(MarketRequest::Snapshots {
                kind: parsed.market,
                symbols: symbols.clone(),
            })
            .await?;
        let (summary, artifact) = quote_summary(&reply, parsed.market, &symbols);
        Ok(output(&summary, &artifact))
    }
}

/// `get_daily_prices`：单个标的的日线 OHLCV。
#[derive(Debug)]
pub struct GetDailyPrices {
    rpc: Arc<MarketRpc>,
}

impl GetDailyPrices {
    #[must_use]
    pub fn new(gateway: Arc<dyn MarketGateway>) -> Self {
        Self {
            rpc: Arc::new(MarketRpc { gateway }),
        }
    }
}

#[async_trait]
impl Tool for GetDailyPrices {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetDailyPricesArgs>(
            GET_DAILY_PRICES_TOOL,
            "查**一个**标的的日线 OHLCV（未复权口径以上游为准，`price_treatment` 见返回的 artifact）：\
             趋势、区间涨跌、成交量、画图都用它。\
             默认最近 30 个交易日；也可以给 days（最多 500）或 start_date/end_date（YYYY-MM-DD，含首尾）。\
             金额带 ISO 4217 货币码，日期按标的交易所时区（artifact 的 timezone 字段）。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        // 先按 schema 校验：`symbol` 的 `pattern` / `length`、`days` 的 `range`、
        // 日期字段的 `pattern` 都在这里生效（serde 只做类型收窄，不看这些）。
        let spec = <Self as Tool>::spec(self);
        roostbot_tools::tool_args::validate_args(&spec.parameters, &args)
            .map_err(ToolError::from)?;
        let parsed: GetDailyPricesArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let symbol = normalize_symbol(&parsed.symbol)?;
        let start = parse_date(parsed.start_date.as_deref(), "start_date")?;
        let end = parse_date(parsed.end_date.as_deref(), "end_date")?;
        if let (Some(start), Some(end)) = (start, end)
            && start > end
        {
            return Err(ToolError::InvalidArgs(format!(
                "start_date（{start}）不能晚于 end_date（{end}）"
            )));
        }

        // `days` 既决定默认取多长的历史，也决定**最多返回多少根**。
        // 给了显式起点时，不拿默认的 30 天去截断用户要的区间。
        let days = parsed.days.map_or_else(
            || {
                if start.is_some() {
                    MAX_DAILY_DAYS
                } else {
                    DEFAULT_DAILY_DAYS
                }
            },
            |days| days.clamp(1, MAX_DAILY_DAYS),
        );
        let from = match start {
            Some(start) => Some(start.format("%Y-%m-%d").to_string()),
            None => days_back(days),
        };
        let to = end.map(|end| end.format("%Y-%m-%d").to_string());

        let reply = self
            .rpc
            .fetch(MarketRequest::Daily {
                kind: parsed.market,
                symbol: symbol.clone(),
                from,
                to,
            })
            .await?;
        let (summary, artifact) = daily_summary(&reply, parsed.market, &symbol, days as usize);
        Ok(output(&summary, &artifact))
    }
}

/// `get_market_overview`：市场状态 + 主要指数。
#[derive(Debug)]
pub struct GetMarketOverview {
    rpc: Arc<MarketRpc>,
}

impl GetMarketOverview {
    #[must_use]
    pub fn new(gateway: Arc<dyn MarketGateway>) -> Self {
        Self {
            rpc: Arc::new(MarketRpc { gateway }),
        }
    }
}

#[async_trait]
impl Tool for GetMarketOverview {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetMarketOverviewArgs>(
            GET_MARKET_OVERVIEW_TOOL,
            "市场概览：当前市场状态（开市/盘前/盘后/休市、上游服务器时间）与主要指数\
             （GSPC、IXIC、DJI、RUT、VIX）的最新点位与涨跌。\
             没有参数；要某个具体标的的报价用 get_quote，要历史指数用 get_daily_prices（market=indexes）。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        // 无参数，但仍要按 schema 反序列化：模型给的额外字段不应静默放过。
        let _: GetMarketOverviewArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let indexes = self
            .rpc
            .fetch(MarketRequest::Snapshots {
                kind: MarketKind::Indexes,
                symbols: OVERVIEW_INDEX_SYMBOLS
                    .iter()
                    .map(|symbol| (*symbol).to_owned())
                    .collect(),
            })
            .await;
        let status = self.rpc.fetch(MarketRequest::MarketStatus).await;
        let (summary, artifact) = overview_summary(indexes, status)?;
        Ok(output(&summary, &artifact))
    }
}

/// `get_company_overview` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetCompanyOverviewArgs {
    /// 标的代码（单个），如 `AAPL` / `600519.SH` / `0700.HK`。
    #[schemars(length(min = 1, max = 32), pattern(r"^\s*[A-Za-z0-9._^\-]+\s*$"))]
    pub symbol: String,
}

/// `get_earnings` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetEarningsArgs {
    /// 标的代码（单个），如 `AAPL` / `600519.SH` / `0700.HK`。
    #[schemars(length(min = 1, max = 32), pattern(r"^\s*[A-Za-z0-9._^\-]+\s*$"))]
    pub symbol: String,
    /// 可选报告期：`2026Q3` / `2026/Q3` / `2026-09-30`。不给就返回最近 4 个季度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 16), pattern(r"^\s*[0-9A-Za-z/\-]+\s*$"))]
    pub period: Option<String>,
}

/// `get_company_overview`：一次返回报价、财务、分析师与 earnings 快照。
#[derive(Debug)]
pub struct GetCompanyOverview {
    rpc: Arc<MarketRpc>,
}

impl GetCompanyOverview {
    #[must_use]
    pub fn new(gateway: Arc<dyn MarketGateway>) -> Self {
        Self {
            rpc: Arc::new(MarketRpc { gateway }),
        }
    }
}

#[async_trait]
impl Tool for GetCompanyOverview {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetCompanyOverviewArgs>(
            GET_COMPANY_OVERVIEW_TOOL,
            "一次调用返回公司快照：最新报价、公司资料、季度财务 / 现金流 / 价格表现、\
             分析师目标价与评级变化、最近几个季度的 earnings（营收 / 净利 / EPS / 利润率）。\
             优先用这个工具，不要再用 get_quote + get_daily_prices + 财务 MCP 逐项拼；\
             长尾数据仍可用 MCP，网页新闻用 news / web_search。\
             字段带 as_of / source / currency；某一块取不到时 artifact.fallbacks 会写明来源与原因，\
             不会静默返回空。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        roostbot_tools::tool_args::validate_args(&spec.parameters, &args)
            .map_err(ToolError::from)?;
        let parsed: GetCompanyOverviewArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let symbol = normalize_symbol(&parsed.symbol)?;

        // 两个请求共用同一个网关（缓存 / 熔断在下层）；分析师块是附加数据，
        // 失败时降级成 fallback note。
        let overview = self
            .rpc
            .fetch(MarketRequest::Overview {
                symbol: symbol.clone(),
            })
            .await?;
        let analyst = self
            .rpc
            .fetch(MarketRequest::AnalystData {
                symbol: symbol.clone(),
            })
            .await;
        let (summary, artifact) = company_overview_summary(&symbol, &overview, &analyst);
        Ok(output(&summary, &artifact))
    }
}

/// `get_earnings`：最近几个季度的营收 / 净利 / EPS 与利润率。
#[derive(Debug)]
pub struct GetEarnings {
    rpc: Arc<MarketRpc>,
}

impl GetEarnings {
    #[must_use]
    pub fn new(gateway: Arc<dyn MarketGateway>) -> Self {
        Self {
            rpc: Arc::new(MarketRpc { gateway }),
        }
    }
}

#[async_trait]
impl Tool for GetEarnings {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetEarningsArgs>(
            GET_EARNINGS_TOOL,
            "查最近几个季度的 earnings：营收、净利、稀释 EPS、毛利率 / 净利率，可按 period\
             （`2026Q3` / `2026-09-30`）选一期。beat/miss、guidance、earnings call 链接只在\
             上游真的提供时返回；缺数据会在 artifact.fallbacks 里说明，不编造一致预期。\
             要完整公司快照用 get_company_overview。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        roostbot_tools::tool_args::validate_args(&spec.parameters, &args)
            .map_err(ToolError::from)?;
        let parsed: GetEarningsArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let symbol = normalize_symbol(&parsed.symbol)?;
        let reply = self
            .rpc
            .fetch(MarketRequest::Overview {
                symbol: symbol.clone(),
            })
            .await?;
        let (summary, artifact) = earnings_summary(&symbol, &reply, parsed.period.as_deref())?;
        Ok(output(&summary, &artifact))
    }
}

// ---------------------------------------------------------------- 参数校验

/// 规范化单个 symbol：去空白、大写、只允许安全字符。
///
/// 为什么限制字符集：symbol 会被原样拼进上游的 query（逗号分隔），允许 `&`
/// 或 `,` 等于让模型注入第二个参数。这里只放行代码里真实出现的字符
/// （`AAPL` / `600519.SH` / `0700.HK` / `BRK-B`），其余明确报参数错。
fn normalize_symbol(raw: &str) -> Result<String, ToolError> {
    let symbol = raw.trim().to_uppercase();
    if symbol.is_empty() {
        return Err(ToolError::InvalidArgs(
            "symbol 不能为空：给一个标的代码，如 AAPL / 600519.SH / 0700.HK".to_owned(),
        ));
    }
    if !symbol
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '^'))
    {
        return Err(ToolError::InvalidArgs(format!(
            "symbol 含非法字符：{raw:?}（只允许字母、数字与 . - _ ^；逗号/空格/& 都不行）"
        )));
    }
    Ok(symbol)
}

/// 批量规范化：去重、保持输入顺序、限制数量。
fn normalize_symbols(raw: &[String]) -> Result<Vec<String>, ToolError> {
    let mut out: Vec<String> = Vec::new();
    for raw in raw {
        let symbol = normalize_symbol(raw)?;
        if !out.contains(&symbol) {
            out.push(symbol);
        }
    }
    if out.is_empty() {
        return Err(ToolError::InvalidArgs(format!(
            "symbols 不能为空：至少给 1 个标的代码（最多 {MAX_QUOTE_SYMBOLS} 个）"
        )));
    }
    if out.len() > MAX_QUOTE_SYMBOLS {
        return Err(ToolError::InvalidArgs(format!(
            "symbols 最多 {MAX_QUOTE_SYMBOLS} 个，本次给了 {} 个；请分多次查",
            out.len()
        )));
    }
    Ok(out)
}

/// 解析 `YYYY-MM-DD`；给了但格式不对是参数错误（不静默忽略）。
fn parse_date(raw: Option<&str>, field: &str) -> Result<Option<NaiveDate>, ToolError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map(Some)
        .map_err(|_| {
            ToolError::InvalidArgs(format!(
                "{field} 必须是 YYYY-MM-DD（例如 2026-11-27），得到 {raw:?}"
            ))
        })
}

/// `days` 个交易日大约覆盖多少个自然日：`days * 7 / 5` 是周末的折算，再留 5 天
/// 吃掉节假日。多取几根总比少取好，返回前会按 `days` 截断。
fn days_back(days: u32) -> Option<String> {
    let calendar = u64::from(days) * 7 / 5 + 5;
    Utc::now()
        .date_naive()
        .checked_sub_days(Days::new(calendar))
        .map(|date| date.format("%Y-%m-%d").to_string())
}

// ---------------------------------------------------------------- 摘要 / artifact

/// `content = {summary, artifact}`，`preview` = 摘要的第一条数据行。
fn output(summary: &str, artifact: &Value) -> ToolOutput {
    let preview = summary
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && !line.starts_with("数据时间")
                && !line.starts_with("时间轴")
                && !line.starts_with("区间：")
        })
        .unwrap_or("行情数据")
        .chars()
        .take(200)
        .collect();
    ToolOutput {
        content: json!({ "summary": summary, "artifact": artifact }).to_string(),
        preview,
        events: Vec::new(),
        artifact: None,
    }
}

/// 信封头：数据时间 + 来源 + 降级提示。
fn stamp(reply: &MarketReply) -> String {
    let as_of = if reply.as_of.trim().is_empty() {
        "未知".to_owned()
    } else {
        reply.as_of.clone()
    };
    let mut line = format!("数据时间：{as_of} · 来源：{}", reply.source);
    if reply.stale {
        line.push_str(" · ⚠ 这是上游失败时返回的**过期缓存**，数字不是最新");
    }
    line
}

/// 从信封 `data` 里取快照行。上游可能给 `{snapshots}` / `{results}` / `{data}`
/// 或裸数组（代理层只透传、不重排字段），这里全部兼容。
fn snapshot_rows(data: &Value) -> &[Value] {
    for key in ["snapshots", "results", "data"] {
        if let Some(rows) = data.get(key).and_then(Value::as_array) {
            return rows;
        }
    }
    data.as_array().map_or(&[], Vec::as_slice)
}

/// 日线行：上游 `{symbol, data: [bars], count, …}`。
fn bar_rows(data: &Value) -> &[Value] {
    if let Some(rows) = data.get("data").and_then(Value::as_array) {
        return rows;
    }
    data.as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
}

fn integer(value: &Value, key: &str) -> Option<i64> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .or_else(|| value.get(key).and_then(Value::as_f64).map(|n| n as i64))
}

/// 千分位分组（`1234567.5` → `1,234,567.5`）。
fn group_thousands(raw: &str) -> String {
    let (sign, rest) = raw.strip_prefix('-').map_or(("", raw), |rest| ("-", rest));
    let (integer, fraction) = rest
        .split_once('.')
        .map_or((rest, None), |(i, f)| (i, Some(f)));
    let mut out = String::with_capacity(raw.len() + integer.len() / 3 + 1);
    out.push_str(sign);
    for (index, ch) in integer.chars().enumerate() {
        if index > 0 && (integer.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if let Some(fraction) = fraction {
        out.push('.');
        out.push_str(fraction);
    }
    out
}

/// 金额：两位小数 + 千分位 + ISO 4217 货币码（如 `1,680.50 CNY`）。
fn fmt_money(value: f64, currency: Option<&str>) -> String {
    let amount = group_thousands(&format!("{value:.2}"));
    match currency.filter(|code| !code.is_empty()) {
        Some(code) => format!("{amount} {code}"),
        None => amount,
    }
}

/// 涨跌额 / 涨跌幅：`+12.30（+0.74%）`。
fn fmt_change(row: &Value, currency: Option<&str>) -> Option<String> {
    let change = number(row, "change");
    let percent = number(row, "change_percent");
    match (change, percent) {
        (None, None) => None,
        (change, percent) => {
            let mut parts = Vec::new();
            if let Some(change) = change {
                parts.push(format_sign(change, currency));
            }
            if let Some(percent) = percent {
                parts.push(format!("{percent:+.2}%"));
            }
            Some(parts.join("，"))
        }
    }
}

/// 带符号的金额：`+12.30 USD` / `-12.30 USD`。
fn format_sign(value: f64, currency: Option<&str>) -> String {
    let text = fmt_money(value.abs(), currency);
    if value < 0.0 {
        format!("-{text}")
    } else {
        format!("+{text}")
    }
}

/// 成交量：整数 + 千分位（缺失给 `-`，不拿 0 冒充）。
fn fmt_volume(row: &Value) -> String {
    integer(row, "volume").map_or_else(
        || "-".to_owned(),
        |volume| group_thousands(&volume.to_string()),
    )
}

/// 报价行里的时间：上游给 Unix 毫秒（`SnapshotData.as_of`），也兼容 RFC 3339 字符串。
///
/// **永远不把裸 epoch 交给模型**：毫秒必须能落成带 `Z` 的 RFC 3339，否则不显示。
fn fmt_row_time(row: &Value) -> Option<String> {
    match row.get("as_of") {
        Some(Value::Number(number)) => number.as_i64().and_then(format_epoch_ms),
        Some(Value::String(raw)) => DateTime::parse_from_rfc3339(raw)
            .ok()
            .and_then(|time| format_epoch_ms(time.timestamp_millis())),
        _ => None,
    }
}

fn format_epoch_ms(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|time| time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// 单条快照 → 一到两行文本。
fn quote_line(row: &Value) -> String {
    let symbol = text(row, "symbol").unwrap_or("?");
    let name = text(row, "name")
        .or_else(|| text(row, "name_local"))
        .or_else(|| text(row, "name_en"));
    let currency = text(row, "currency");
    let mut line = String::new();
    line.push_str(symbol);
    if let Some(name) = name {
        line.push(' ');
        line.push_str(name);
    }
    line.push('：');
    if let Some(price) = number(row, "price") {
        line.push_str(&fmt_money(price, currency));
        if let Some(change) = fmt_change(row, currency) {
            line.push('（');
            line.push_str(&change);
            line.push('）');
        }
    } else {
        line.push_str("上游没有返回价格");
    }

    let mut details = Vec::new();
    if let Some(previous) = number(row, "previous_close") {
        details.push(format!("前收 {}", fmt_money(previous, currency)));
    }
    let mut session = Vec::new();
    for (key, label) in [("open", "开"), ("high", "高"), ("low", "低")] {
        if let Some(value) = number(row, key) {
            session.push(format!("{label} {}", fmt_money(value, currency)));
        }
    }
    if !session.is_empty() {
        details.push(session.join(" "));
    }
    details.push(format!("量 {}", fmt_volume(row)));
    if let Some(time) = fmt_row_time(row) {
        details.push(format!("报价时间 {time}"));
    }
    line.push('\n');
    line.push_str("  ");
    line.push_str(&details.join(" · "));
    line
}

/// 请求了但上游没返回的 symbol（含 `requested` 别名——上游可能换一种拼写回）。
fn missing_symbols(requested: &[String], rows: &[Value]) -> Vec<String> {
    let mut answered: Vec<String> = Vec::new();
    for row in rows {
        if let Some(symbol) = text(row, "symbol") {
            answered.push(symbol.to_uppercase());
        }
        if let Some(aliases) = row.get("requested").and_then(Value::as_array) {
            for alias in aliases.iter().filter_map(Value::as_str) {
                answered.push(alias.trim().to_uppercase());
            }
        }
    }
    requested
        .iter()
        .filter(|symbol| !answered.contains(symbol))
        .cloned()
        .collect()
}

/// RFC 3339 时间 → Unix 毫秒（前端 `as_of_ts` 的口径）。
///
/// 解析不了就不给：裸 epoch 不猜，时间串原样留在 `as_of` 里。
fn rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// 一行是否"诚实地实时"：与前端 `lib/freshness::isLiveRow` 同一条判定
/// （测到 `live`，或没有测量但声明 `realtime`）。
///
/// 行里既没有 `tier` 也没有 `freshness` → `None`（老形状，前端按"旧标题"处理）。
fn row_is_live(row: &Value) -> Option<bool> {
    let freshness = row.get("freshness").filter(|value| value.is_object());
    let tier = row.get("tier").and_then(Value::as_str);
    if freshness.is_none() && tier.is_none() {
        return None;
    }
    let measured = freshness
        .and_then(|value| value.get("measured"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let label = freshness
        .and_then(|value| value.get("label"))
        .and_then(Value::as_str);
    Some((measured && label == Some("live")) || (!measured && tier == Some("realtime")))
}

/// 整块报价是否全为实时：只有**每一行都带** freshness/tier 时才下结论，
/// 否则不给这个键（前端 `readQuotes` 自己会按行判断）。
fn all_realtime(rows: &[Value]) -> Option<bool> {
    if rows.is_empty() {
        return None;
    }
    rows.iter()
        .map(row_is_live)
        .collect::<Option<Vec<bool>>>()
        .map(|lives| lives.iter().all(|live| *live))
}

/// `get_quote` 的文本摘要 + artifact。
fn quote_summary(reply: &MarketReply, kind: MarketKind, requested: &[String]) -> (String, Value) {
    let rows = snapshot_rows(&reply.data);
    let missing = missing_symbols(requested, rows);
    let mut lines = vec![format!("## 行情快照（{}）", kind.label()), stamp(reply)];
    if rows.is_empty() {
        lines.push(
            "上游没有返回任何快照行：这些代码今天可能没有报价，或拼写不被上游识别。".to_owned(),
        );
    } else {
        for row in rows {
            lines.push(quote_line(row));
        }
    }
    if !missing.is_empty() {
        lines.push(format!(
            "未返回：{}（上游没有这些代码的报价；确认拼写，或指数用 market=indexes）",
            missing.join(", ")
        ));
    }
    // 单标的报价补一个顶层 `symbol`：前端 `chartSymbolOf` 只认 `quote` /
    // `stock_prices` 的顶层 `symbol`，用它决定卡片点击是否打开该标的的
    // ChartTab；多标的仍回退到工具详情。规范写法优先取上游返回行里的
    // symbol，行缺失时退回请求的写法（卡片本来也不会画出来）。
    let single_symbol = if requested.len() == 1 {
        rows.first()
            .and_then(|row| row.get("symbol"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| requested.first().cloned())
    } else {
        None
    };
    // 形状是前端 `cardReaders.ts::readQuotes` 的契约：`type: "quote"` +
    // `quotes[]`（每行是上游 `SnapshotData` 原样，snake_case）；`as_of_ts`
    // 是块时间戳的另一个口径。额外保留 `market` / `missing` 供摘要复用。
    let mut artifact = json!({
        "type": "quote",
        "market": kind.path_segment(),
        "as_of": reply.as_of,
        "stale": reply.stale,
        "source": reply.source,
        "quotes": rows,
        "missing": missing,
    });
    if let Some(symbol) = single_symbol {
        artifact["symbol"] = json!(symbol);
    }
    if let Some(as_of_ts) = rfc3339_ms(&reply.as_of) {
        artifact["as_of_ts"] = json!(as_of_ts);
    }
    if let Some(all_realtime) = all_realtime(rows) {
        artifact["all_realtime"] = json!(all_realtime);
    }
    (lines.join("\n"), artifact)
}

/// 上游声明的 IANA 时区；解析不了就不猜（退回 UTC 并写明）。
fn parse_timezone(data: &Value) -> Option<chrono_tz::Tz> {
    text(data, "timezone").and_then(|raw| raw.parse::<chrono_tz::Tz>().ok())
}

/// 日线时间戳 → 交易所时区的日期。
fn bar_date(ms: i64, tz: Option<chrono_tz::Tz>) -> Option<String> {
    let utc = DateTime::<Utc>::from_timestamp_millis(ms)?;
    Some(match tz {
        Some(tz) => utc.with_timezone(&tz).format("%Y-%m-%d").to_string(),
        None => utc
            .with_timezone(&chrono_tz::Tz::UTC)
            .format("%Y-%m-%d")
            .to_string(),
    })
}

/// 一根日线。
fn bar_line(row: &Value, tz: Option<chrono_tz::Tz>) -> String {
    let date = integer(row, "time")
        .and_then(|ms| bar_date(ms, tz))
        .unwrap_or_else(|| "日期未知".to_owned());
    let mut line = format!("{date}  ");
    let mut parts = Vec::new();
    for (key, label) in [
        ("open", "开"),
        ("high", "高"),
        ("low", "低"),
        ("close", "收"),
    ] {
        let value = number(row, key).map_or_else(|| "-".to_owned(), |value| format!("{value:.2}"));
        parts.push(format!("{label} {value}"));
    }
    parts.push(format!("量 {}", fmt_volume(row)));
    line.push_str(&parts.join("  "));
    line
}

/// 日线 artifact 的 `stats`：前端 `readStockPrices` 读的键，全部由**这几根
/// bar 自己**算出来（没有的窗口就不给，不拿 0 冒充）。
fn bar_stats(bars: &[Value]) -> Value {
    let closes: Vec<f64> = bars.iter().filter_map(|bar| number(bar, "close")).collect();
    let first = closes.first().copied();
    let last = closes.last().copied();
    let mut stats = serde_json::Map::new();
    if let (Some(first), Some(last)) = (first, last)
        && first != 0.0
    {
        let percent = (last - first) / first * 100.0;
        stats.insert(
            "period_change_pct".to_owned(),
            json!((percent * 100.0).round() / 100.0),
        );
    }
    if let Some(high) = bars
        .iter()
        .filter_map(|bar| number(bar, "high"))
        .reduce(f64::max)
    {
        stats.insert("period_high".to_owned(), json!(high));
    }
    if let Some(low) = bars
        .iter()
        .filter_map(|bar| number(bar, "low"))
        .reduce(f64::min)
    {
        stats.insert("period_low".to_owned(), json!(low));
    }
    let volumes: Vec<f64> = bars
        .iter()
        .filter_map(|bar| number(bar, "volume"))
        .collect();
    if !volumes.is_empty() {
        #[allow(clippy::cast_precision_loss)]
        let average = volumes.iter().sum::<f64>() / volumes.len() as f64;
        stats.insert("avg_volume".to_owned(), json!(average));
    }
    // 简单移动平均：只在这段 bar 真的够长时给（默认 30 天 → 有 MA20、没有 MA50）。
    for (key, window) in [("ma_20", 20usize), ("ma_50", 50)] {
        if closes.len() < window {
            continue;
        }
        let slice = &closes[closes.len() - window..];
        #[allow(clippy::cast_precision_loss)]
        let average = slice.iter().sum::<f64>() / window as f64;
        stats.insert(key.to_owned(), json!(average));
    }
    Value::Object(stats)
}

/// `get_daily_prices` 的文本摘要 + artifact。`limit` 是**最多返回多少根**。
///
/// 文本只列最近 [`MAX_TEXT_BARS`] 根（500 根全塞进 content 会把上下文烧光），
/// artifact 里是完整的 `limit` 根 —— 画图/算指标用结构化那份。
fn daily_summary(
    reply: &MarketReply,
    kind: MarketKind,
    symbol: &str,
    limit: usize,
) -> (String, Value) {
    let tz = parse_timezone(&reply.data);
    let tz_label = text(&reply.data, "timezone").unwrap_or("UTC（上游未声明时区）");
    let currency = text(&reply.data, "currency");
    let rows = bar_rows(&reply.data);
    let kept = &rows[rows.len().saturating_sub(limit)..];
    let shown = &kept[kept.len().saturating_sub(MAX_TEXT_BARS)..];

    let mut lines = vec![
        format!("## 日线（{} {symbol}）", kind.label()),
        stamp(reply),
        format!(
            "时间轴：{tz_label} · 货币：{} · 共 {} 根（{limit} 根上限内取到 {} 根，摘要列出最近 {} 根）",
            currency.unwrap_or("上游未声明"),
            rows.len(),
            kept.len(),
            shown.len(),
        ),
    ];
    let first_date = shown
        .first()
        .and_then(|row| integer(row, "time"))
        .and_then(|ms| bar_date(ms, tz));
    let last_date = shown
        .last()
        .and_then(|row| integer(row, "time"))
        .and_then(|ms| bar_date(ms, tz));
    if let (Some(first), Some(last)) = (first_date.as_deref(), last_date.as_deref()) {
        lines.push(format!("区间：{first} → {last}"));
    }
    for row in shown {
        lines.push(bar_line(row, tz));
    }
    match (
        kept.first().and_then(|row| number(row, "close")),
        kept.last().and_then(|row| number(row, "close")),
    ) {
        (Some(first), Some(last)) if first != 0.0 => {
            let change = last - first;
            let percent = change / first * 100.0;
            lines.push(format!(
                "区间涨跌（{} → {}）：{} → {}（{}，{percent:+.2}%）",
                first_date.as_deref().unwrap_or("首根"),
                last_date.as_deref().unwrap_or("末根"),
                fmt_money(first, currency),
                fmt_money(last, currency),
                format_sign(change, currency),
            ));
        }
        _ => {}
    }
    // 形状是前端 `cardReaders.ts::readStockPrices` 的契约：`type:
    // "stock_prices"`、bars 在 `ohlcv`、货币在 `price_currency`、周期统计在
    // `stats`。`currency` / `market` / `timezone` 等旧键保留（reader 容忍
    // 额外字段），摘要文本不受影响。
    let artifact = json!({
        "type": "stock_prices",
        "market": kind.path_segment(),
        "symbol": symbol,
        "as_of": reply.as_of,
        "stale": reply.stale,
        "source": reply.source,
        "timezone": tz_label,
        "currency": currency,
        "price_currency": currency,
        "asset_class": kind.asset_class(),
        "price_treatment": text(&reply.data, "price_treatment"),
        "chart_interval": "daily",
        "count": kept.len(),
        "total": rows.len(),
        "stats": bar_stats(kept),
        "ohlcv": kept,
    });
    (lines.join("\n"), artifact)
}

/// 市场状态一行。`serverTime` 只在上游给的是带时区的 RFC 3339 时展示，
/// 解析不了就不显示（不把裸时间串当时间交给模型）。
fn market_status_line(status: &Value) -> String {
    let mut parts = vec![format!(
        "市场状态：{}",
        text(status, "market").unwrap_or("未知")
    )];
    for (key, label) in [("afterHours", "盘后"), ("earlyHours", "盘前")] {
        if let Some(active) = status.get(key).and_then(Value::as_bool) {
            parts.push(format!("{label}：{}", if active { "是" } else { "否" }));
        }
    }
    if let Some(server) = text(status, "serverTime")
        && let Ok(time) = DateTime::parse_from_rfc3339(server)
        && let Some(server_time) = format_epoch_ms(time.timestamp_millis())
    {
        parts.push(format!("上游服务器时间：{server_time}"));
    }
    if let Some(providers) = status.get("providers").and_then(Value::as_array) {
        let names: Vec<&str> = providers.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            parts.push(format!("数据源：{}", names.join("/")));
        }
    }
    parts.join(" · ")
}

/// 快照行自带的交易日（`as_of_iso`，退而求其次字符串 `as_of`）：前端
/// `indexRows` 用 `date` 给每根 bar 定日，卡片用它标"这一行是哪天"。
fn row_day(row: &Value) -> Option<String> {
    let raw = match row.get("as_of_iso") {
        Some(Value::String(raw)) => raw.as_str(),
        _ => match row.get("as_of") {
            Some(Value::String(raw)) => raw.as_str(),
            _ => return None,
        },
    };
    let day = raw.get(..10)?;
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()
        .map(|_| day.to_owned())
}

/// 信封 `as_of` 的日历日（venue 时区；代理层 / 原生都把 `as_of` 渲染在
/// 交易所时区，所以前 10 个字符就是当天）。
fn reply_day(raw: &str) -> Option<String> {
    let day = raw.get(..10)?;
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()
        .map(|_| day.to_owned())
}

/// 一条指数快照 → 一根 bar。
///
/// 概览只取快照、不取历史序列（`OVERVIEW_INDEX_SYMBOLS` 一次批量），所以这
/// 根 bar 是**当天 session 的那一根**：开高低收 + 成交量都来自快照，日期来
/// 自行上的行情时间。前端 `indexRows` 用 `ohlcv[-1].close` 当最新点位，所以
/// 一行就够；这不是编出来的历史。
fn snapshot_bar(row: &Value, fallback_day: Option<&str>) -> Option<Value> {
    let close = number(row, "price")?;
    let mut bar = serde_json::Map::new();
    if let Some(day) = row_day(row).or_else(|| fallback_day.map(str::to_owned)) {
        bar.insert("date".to_owned(), json!(day));
    } else if let Some(ms) = integer(row, "as_of") {
        bar.insert("time".to_owned(), json!(ms));
    }
    for key in ["open", "high", "low"] {
        if let Some(value) = number(row, key) {
            bar.insert(key.to_owned(), json!(value));
        }
    }
    bar.insert("close".to_owned(), json!(close));
    if let Some(volume) = row.get("volume").filter(|value| value.is_number()) {
        bar.insert("volume".to_owned(), volume.clone());
    }
    Some(Value::Object(bar))
}

/// 一条指数快照 → 前端 `stats` 读的周期统计（这里"周期"就是这一场）。
fn snapshot_stats(row: &Value) -> Value {
    let mut stats = serde_json::Map::new();
    for (source, target) in [
        ("change_percent", "period_change_pct"),
        ("high", "period_high"),
        ("low", "period_low"),
        ("volume", "avg_volume"),
    ] {
        if let Some(value) = number(row, source) {
            stats.insert(target.to_owned(), json!(value));
        }
    }
    Value::Object(stats)
}

/// 一条指数快照 → 前端 `market_indices` artifact 里的一行
/// （`indexRows` 读 `name` / `ohlcv` / `stats` / `tier` / `freshness` / `source`）。
fn index_entry(row: &Value, fallback_day: Option<&str>) -> Value {
    let mut entry = serde_json::Map::new();
    if let Some(name) = text(row, "name")
        .or_else(|| text(row, "name_local"))
        .or_else(|| text(row, "name_en"))
    {
        entry.insert("name".to_owned(), json!(name));
    }
    if let Some(bar) = snapshot_bar(row, fallback_day) {
        entry.insert("ohlcv".to_owned(), Value::Array(vec![bar]));
    }
    let stats = snapshot_stats(row);
    if stats.as_object().is_some_and(|stats| !stats.is_empty()) {
        entry.insert("stats".to_owned(), stats);
    }
    for key in ["tier", "freshness", "source"] {
        if let Some(value) = row.get(key).filter(|value| !value.is_null()) {
            entry.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(entry)
}

/// 指数快照 → 前端 `market_indices` artifact（嵌套在 `market_overview` 的
/// `indices` 下，由 `unwrapMarketOverview` / `indexRows` 读取）。
fn indices_artifact(reply: &MarketReply, day: Option<&str>) -> Value {
    let mut indices = serde_json::Map::new();
    for row in snapshot_rows(&reply.data) {
        let Some(symbol) = text(row, "symbol") else {
            continue;
        };
        indices.insert(symbol.to_owned(), index_entry(row, day));
    }
    json!({
        "type": "market_indices",
        "as_of": reply.as_of,
        "stale": reply.stale,
        "source": reply.source,
        "indices": indices,
    })
}

/// `get_market_overview` 的文本摘要 + artifact。
///
/// 两个上游调用（指数快照 + 市场状态）互相独立：一个失败时仍然返回另一个，
/// 并明确写出哪一块取不到；**两个都失败**才整体报错。
fn overview_summary(
    indexes: Result<MarketReply, ToolError>,
    status: Result<MarketReply, ToolError>,
) -> Result<(String, Value), ToolError> {
    let (indexes, index_error) = match indexes {
        Ok(reply) => (Some(reply), None),
        Err(err) => (None, Some(err)),
    };
    let (status, status_error) = match status {
        Ok(reply) => (Some(reply), None),
        Err(err) => (None, Some(err)),
    };
    if indexes.is_none() && status.is_none() {
        return Err(index_error.unwrap_or_else(|| {
            status_error.unwrap_or_else(|| ToolError::Failed("市场概览没有任何可用数据".to_owned()))
        }));
    }

    let as_of = indexes
        .as_ref()
        .map(|reply| reply.as_of.clone())
        .or_else(|| status.as_ref().map(|reply| reply.as_of.clone()))
        .unwrap_or_default();
    let stale = indexes.as_ref().is_some_and(|reply| reply.stale)
        || status.as_ref().is_some_and(|reply| reply.stale);
    let source = indexes
        .as_ref()
        .map(|reply| reply.source.clone())
        .or_else(|| status.as_ref().map(|reply| reply.source.clone()))
        .unwrap_or_else(|| "upstream".to_owned());

    let mut lines = vec![
        "## 市场概览".to_owned(),
        stamp(&MarketReply {
            data: Value::Null,
            as_of: as_of.clone(),
            stale,
            source: source.clone(),
        }),
    ];
    match &status {
        Some(reply) => lines.push(market_status_line(&reply.data)),
        None => lines.push(format!(
            "市场状态：取不到（{}）",
            status_error
                .as_ref()
                .map_or_else(|| "上游失败".to_owned(), ToString::to_string)
        )),
    }
    match &indexes {
        Some(reply) => {
            let rows = snapshot_rows(&reply.data);
            if rows.is_empty() {
                lines.push("指数：上游没有返回任何指数快照".to_owned());
            } else {
                lines.push("指数：".to_owned());
                for row in rows {
                    lines.push(quote_line(row));
                }
            }
        }
        None => lines.push(format!(
            "指数：取不到（{}）",
            index_error
                .as_ref()
                .map_or_else(|| "上游失败".to_owned(), ToString::to_string)
        )),
    }
    // 形状是前端 `cardReaders.ts::unwrapMarketOverview` / `indexRows` /
    // `sectorRows` 的契约：`indices` / `sectors` 各是一个完整的旧 artifact
    // （`market_indices` / `sector_performance`），卡片把它们原样嵌套进来。
    // 指数只来自快照，所以每行一根"当天 session"的 bar（见 `snapshot_bar`）；
    // 板块没有上游接口，`sectors` 恒为空数组（前端 hasSectors=false，不画）。
    let day = indexes
        .as_ref()
        .and_then(|reply| snapshot_rows(&reply.data).iter().filter_map(row_day).max())
        .or_else(|| reply_day(&as_of));
    let sectors = json!({
        "type": "sector_performance",
        "as_of": as_of,
        "stale": stale,
        "source": source,
        "sectors": [],
    });
    let artifact = json!({
        "type": "market_overview",
        "region": "us",
        "date": day,
        "as_of": as_of,
        "stale": stale,
        "source": source,
        "indices": indexes
            .as_ref()
            .map(|reply| indices_artifact(reply, day.as_deref())),
        "sectors": sectors,
        "status": status.as_ref().map(|reply| {
            json!({
                "as_of": reply.as_of,
                "stale": reply.stale,
                "source": reply.source,
                "data": reply.data,
            })
        }),
    });
    Ok((lines.join("\n"), artifact))
}

// ---------------------------------------------------- 公司概览 / earnings

/// 上游概览里的季度财务（由旧到新）。
fn quarterly_fundamentals(data: &Value) -> Vec<Value> {
    data.get("quarterlyFundamentals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 取最后 `limit` 个季度（保持由旧到新）。
fn latest_quarters(quarters: &[Value], limit: usize) -> Vec<Value> {
    quarters[quarters.len().saturating_sub(limit)..].to_vec()
}

/// 一个季度的摘要行：营收 / 净利 / EPS / 利润率。
fn quarter_line(quarter: &Value, currency: Option<&str>) -> String {
    let period = text(quarter, "period")
        .or_else(|| text(quarter, "date"))
        .unwrap_or("?");
    let mut parts = Vec::new();
    if let Some(revenue) = number(quarter, "revenue") {
        parts.push(format!("营收 {}", fmt_money(revenue, currency)));
    }
    if let Some(net_income) = number(quarter, "netIncome") {
        parts.push(format!("净利 {}", fmt_money(net_income, currency)));
    }
    if let Some(eps) = number(quarter, "epsDiluted") {
        parts.push(format!("EPS {eps:.2}"));
    }
    for (key, label) in [("grossMargin", "毛利率"), ("netMargin", "净利率")] {
        if let Some(margin) = number(quarter, key) {
            parts.push(format!("{label} {:.1}%", margin * 100.0));
        }
    }
    if parts.is_empty() {
        format!("{period}：上游没有返回可读财务字段")
    } else {
        format!("{period}：{}", parts.join(" · "))
    }
}

/// 报价一块（来自 `overview.quote`）的摘要。
fn overview_quote_line(data: &Value, currency: Option<&str>) -> String {
    let Some(quote) = data.get("quote").filter(|value| value.is_object()) else {
        return "报价：上游没有返回报价块".to_owned();
    };
    let Some(price) = number(quote, "price") else {
        return "报价：上游没有返回价格".to_owned();
    };
    let mut line = format!("报价：{}", fmt_money(price, currency));
    let mut change = Vec::new();
    if let Some(amount) = number(quote, "change") {
        change.push(format_sign(amount, currency));
    }
    if let Some(percent) = number(quote, "changePct") {
        change.push(format!("{percent:+.2}%"));
    }
    if !change.is_empty() {
        line.push('（');
        line.push_str(&change.join("，"));
        line.push('）');
    }
    let mut details = Vec::new();
    if let Some(previous) = number(quote, "previousClose") {
        details.push(format!("前收 {}", fmt_money(previous, currency)));
    }
    if let Some(high) = number(quote, "yearHigh") {
        details.push(format!("52 周高 {}", fmt_money(high, currency)));
    }
    if let Some(low) = number(quote, "yearLow") {
        details.push(format!("52 周低 {}", fmt_money(low, currency)));
    }
    if let Some(cap) = number(quote, "marketCap") {
        details.push(format!("市值 {}", fmt_money(cap, currency)));
    }
    if let Some(pe) = number(quote, "pe") {
        details.push(format!("PE {pe:.2}"));
    }
    if let Some(as_of) = text(quote, "as_of_local") {
        details.push(format!("报价时间 {as_of}"));
    }
    if !details.is_empty() {
        line.push('\n');
        line.push_str("  ");
        line.push_str(&details.join(" · "));
    }
    line
}

/// 分析师一块的文本行；回包原样进 artifact（不重新拼数字）。
fn analyst_lines(reply: &MarketReply, currency: Option<&str>) -> Vec<String> {
    let data = &reply.data;
    let mut lines = vec![format!(
        "数据时间：{} · 来源：{}",
        reply.as_of, reply.source
    )];
    match data.get("priceTargets").filter(|value| value.is_object()) {
        Some(targets) => {
            let mut parts = Vec::new();
            if let Some(consensus) = number(targets, "targetConsensus") {
                parts.push(format!("一致目标价 {}", fmt_money(consensus, currency)));
            }
            if let Some(low) = number(targets, "targetLow") {
                parts.push(format!("低 {}", fmt_money(low, currency)));
            }
            if let Some(high) = number(targets, "targetHigh") {
                parts.push(format!("高 {}", fmt_money(high, currency)));
            }
            if let Some(as_of) = text(targets, "asOf") {
                parts.push(format!("截至 {as_of}"));
            }
            if let Some(size) = integer(targets, "sampleSize") {
                parts.push(format!("样本 {size}"));
            }
            lines.push(format!("目标价：{}", parts.join(" · ")));
        }
        None => lines.push("目标价：上游没有近期目标价（空值代表没有覆盖，不是 0）".to_owned()),
    }
    let grades = data
        .get("grades")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if grades.is_empty() {
        lines.push("评级变化：最近没有可识别的上调 / 下调".to_owned());
    } else {
        for grade in grades.iter().rev().take(3) {
            let action = text(grade, "action").unwrap_or("rating");
            let firm = text(grade, "firm").unwrap_or("?");
            let rating = text(grade, "rating").unwrap_or("?");
            let published = text(grade, "date").unwrap_or("?");
            lines.push(format!("评级变化：{published} {firm} {action} → {rating}"));
        }
    }
    lines
}

/// `get_company_overview` 的文本摘要 + artifact。
///
/// 概览是主数据（失败即整体失败）；分析师块是附加数据——取不到时仍返回
/// 概览，并在 `fallbacks` 里写明来源与原因，**不拿空对象冒充成功**。
fn company_overview_summary(
    symbol: &str,
    overview: &MarketReply,
    analyst: &Result<MarketReply, ToolError>,
) -> (String, Value) {
    let data = &overview.data;
    let currency = text(data, "currency").or_else(|| text(data, "reportedCurrency"));
    let name = text(data, "name")
        .or_else(|| text(data, "nameLocal"))
        .or_else(|| text(data, "nameEn"));
    let quarters = quarterly_fundamentals(data);
    let recent = latest_quarters(&quarters, 4);
    let mut fallbacks: Vec<Value> = Vec::new();

    if overview.stale {
        fallbacks.push(json!({
            "source": overview.source,
            "reason": "上游失败时返回的过期缓存（stale=true），数字不是最新",
        }));
    }

    let header = name.map_or_else(
        || format!("## 公司概览 {symbol}"),
        |name| format!("## 公司概览 {symbol}（{name}）"),
    );
    let mut lines = vec![
        header,
        stamp(overview),
        format!("币种：{}", currency.unwrap_or("上游未声明")),
        overview_quote_line(data, currency),
    ];

    if let Some(profile) = data.get("profile").filter(|value| value.is_object()) {
        let mut parts = Vec::new();
        for (key, label) in [
            ("industry", "行业"),
            ("country", "国家"),
            ("exchange", "交易所"),
            ("website", "网站"),
        ] {
            if let Some(value) = text(profile, key) {
                parts.push(format!("{label} {value}"));
            }
        }
        if let Some(employees) = integer(profile, "employees") {
            parts.push(format!("员工 {employees}"));
        }
        if !parts.is_empty() {
            lines.push(format!("资料：{}", parts.join(" · ")));
        }
    }

    if recent.is_empty() {
        lines.push("财务：上游没有返回季度财务".to_owned());
        fallbacks.push(json!({
            "source": "financials",
            "reason": "上游 overview 没有 quarterlyFundamentals（原生东财 F10 目前只覆盖美股；A 股 / 港股请用长尾 MCP 或用户文件补充）",
        }));
    } else {
        lines.push(format!("财务（最近 {} 个季度）：", recent.len()));
        for quarter in &recent {
            lines.push(quarter_line(quarter, currency));
        }
    }

    if let Some(cash) = data
        .get("cashFlow")
        .and_then(Value::as_array)
        .and_then(|rows| rows.last())
    {
        let mut parts = Vec::new();
        if let Some(value) = number(cash, "operatingCashFlow") {
            parts.push(format!("经营现金流 {}", fmt_money(value, currency)));
        }
        if let Some(value) = number(cash, "freeCashFlow") {
            parts.push(format!("自由现金流 {}", fmt_money(value, currency)));
        }
        if !parts.is_empty() {
            let period = text(cash, "period").unwrap_or("最新季度");
            lines.push(format!("现金流（{period}）：{}", parts.join(" · ")));
        }
    }

    let analyst_data = match analyst {
        Ok(reply) => {
            lines.push("## 分析师共识".to_owned());
            lines.extend(analyst_lines(reply, currency));
            reply.data.clone()
        }
        Err(err) => {
            let reason = err.to_string();
            fallbacks.push(json!({
                "source": "analyst-data",
                "reason": reason,
            }));
            lines.push(format!("分析师：取不到（{reason}）"));
            Value::Null
        }
    };

    let revenue_segments = data
        .get("revenueByProduct")
        .or_else(|| data.get("revenueSegments"))
        .cloned()
        .unwrap_or(Value::Null);
    if revenue_segments.is_null() {
        fallbacks.push(json!({
            "source": "revenue-segments",
            "reason": "上游没有收入分部数据；需要时用长尾 MCP（AKShare / yfinance）或用户提供的财报",
        }));
    }
    let earnings_call_url = text(data, "earningsCallUrl")
        .or_else(|| text(data, "earnings_call_url"))
        .map(str::to_owned);

    // 形状对齐 dsalpha 的 company overview artifact：quote / financials /
    // analyst / earnings 四个块，另加 as_of / source / currency / fallbacks。
    let artifact = json!({
        "type": "company_overview",
        "symbol": symbol,
        "name": name,
        "currency": currency,
        "reported_currency": text(data, "reportedCurrency"),
        "as_of": overview.as_of,
        "stale": overview.stale,
        "source": overview.source,
        "asset_class": text(data, "assetClass"),
        "quote": data.get("quote").cloned().unwrap_or(Value::Null),
        "profile": data.get("profile").cloned().unwrap_or(Value::Null),
        "financials": {
            "quarterly": quarters,
            "cash_flow": data.get("cashFlow").cloned().unwrap_or(json!([])),
            "performance": data.get("performance").cloned().unwrap_or(Value::Null),
            "revenue_segments": revenue_segments,
        },
        "earnings": {
            "periods": recent,
            "earnings_call_url": earnings_call_url,
        },
        "analyst": analyst_data,
        "fallbacks": fallbacks,
    });
    (lines.join("\n"), artifact)
}

/// 报告期归一化：忽略大小写与 `/`、`-`、空格（`2026/Q3` == `2026Q3`，
/// `2026-09-30` == `20260930`）。
fn normalize_period(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .replace(['/', '-', ' ', '_'], "")
}

/// 选出要展示的季度。给了 `period` 但匹配不到是参数错误（附上可用报告期）。
fn select_earnings_periods(
    quarters: Vec<Value>,
    period: Option<&str>,
) -> Result<Vec<Value>, ToolError> {
    let Some(period) = period.map(str::trim).filter(|period| !period.is_empty()) else {
        return Ok(latest_quarters(&quarters, 4));
    };
    let needle = normalize_period(period);
    let available: Vec<String> = quarters
        .iter()
        .filter_map(|quarter| {
            text(quarter, "period")
                .or_else(|| text(quarter, "date"))
                .map(str::to_owned)
        })
        .collect();
    let matched: Vec<Value> = quarters
        .into_iter()
        .filter(|quarter| {
            text(quarter, "period").map(normalize_period) == Some(needle.clone())
                || text(quarter, "date").map(normalize_period) == Some(needle.clone())
        })
        .collect();
    if matched.is_empty() {
        return Err(ToolError::InvalidArgs(format!(
            "找不到报告期 {period:?}；可用报告期：{}",
            if available.is_empty() {
                "（上游没有返回季度财务）".to_owned()
            } else {
                available.join(", ")
            }
        )));
    }
    Ok(matched)
}

/// `get_earnings` 的文本摘要 + artifact。
///
/// beat/miss、guidance、earnings call 链接只有上游提供时才填；缺的写进
/// `fallbacks`，不拿 0 或猜测值冒充一致预期。
fn earnings_summary(
    symbol: &str,
    reply: &MarketReply,
    period: Option<&str>,
) -> Result<(String, Value), ToolError> {
    let data = &reply.data;
    let currency = text(data, "currency").or_else(|| text(data, "reportedCurrency"));
    let quarters = quarterly_fundamentals(data);
    if quarters.is_empty() {
        return Err(ToolError::coded(
            "earnings_unavailable",
            "上游没有返回季度财务（quarterlyFundamentals）。原生东财 F10 目前只覆盖美股；\
             A 股 / 港股请用长尾 MCP（AKShare / yfinance）或用户提供的财报。\
             这不再是静默空结果：本次调用没有可用的 earnings 数据。",
        ));
    }
    let selected = select_earnings_periods(quarters, period)?;
    let mut fallbacks: Vec<Value> = Vec::new();
    if reply.stale {
        fallbacks.push(json!({
            "source": reply.source,
            "reason": "上游失败时返回的过期缓存（stale=true），数字不是最新",
        }));
    }

    let beat_miss = data
        .get("earningsSurprises")
        .or_else(|| data.get("earnings_surprises"))
        .cloned()
        .unwrap_or(Value::Null);
    if beat_miss.is_null() {
        fallbacks.push(json!({
            "source": "consensus",
            "reason": "上游没有分析师一致预期 EPS，无法判定 beat/miss（不拿猜测值冒充）",
        }));
    }
    let guidance = data.get("guidance").cloned().unwrap_or(Value::Null);
    if guidance.is_null() {
        fallbacks.push(json!({
            "source": "guidance",
            "reason": "上游没有公司指引（guidance）数据",
        }));
    }
    let earnings_call_url = text(data, "earningsCallUrl")
        .or_else(|| text(data, "earnings_call_url"))
        .map(str::to_owned);
    if earnings_call_url.is_none() {
        fallbacks.push(json!({
            "source": "earnings-call",
            "reason": "上游没有 earnings call / transcript 链接；美股可再用 get_sec_filing 查 8-K 的 exhibit 99.1 业绩发布",
        }));
    }

    let mut lines = vec![
        format!("## Earnings {symbol}"),
        stamp(reply),
        format!("币种：{}", currency.unwrap_or("上游未声明")),
        format!("报告期：{}", selected.len()),
    ];
    for quarter in &selected {
        lines.push(quarter_line(quarter, currency));
    }
    match &beat_miss {
        Value::Null => lines.push("Beat/miss：上游没有一致预期，无法判定".to_owned()),
        value => lines.push(format!("Beat/miss：{value}")),
    }
    match &guidance {
        Value::Null => lines.push("Guidance：上游没有提供".to_owned()),
        value => lines.push(format!("Guidance：{value}")),
    }
    lines.push(match &earnings_call_url {
        Some(url) => format!("Earnings call：{url}"),
        None => "Earnings call：上游没有提供链接".to_owned(),
    });
    if !fallbacks.is_empty() {
        lines.push("## Fallback".to_owned());
        for note in &fallbacks {
            let source = note.get("source").and_then(Value::as_str).unwrap_or("?");
            let reason = note.get("reason").and_then(Value::as_str).unwrap_or("?");
            lines.push(format!("- {source}：{reason}"));
        }
    }

    let artifact = json!({
        "type": "earnings",
        "symbol": symbol,
        "currency": currency,
        "as_of": reply.as_of,
        "stale": reply.stale,
        "source": reply.source,
        "periods": selected,
        "beat_miss": beat_miss,
        "guidance": guidance,
        "earnings_call_url": earnings_call_url,
        "fallbacks": fallbacks,
    });
    Ok((lines.join("\n"), artifact))
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use roostbot_core::{RunId, ThreadId, TurnId};
    use serde_json::json;

    use super::*;

    /// 假网关：按顺序回放预置结果，并记录收到的请求（离网）。
    #[derive(Debug)]
    struct FakeGateway {
        replies: Mutex<VecDeque<Result<MarketReply, MarketGatewayError>>>,
        requests: Mutex<Vec<MarketRequest>>,
        calls: AtomicUsize,
    }

    impl FakeGateway {
        fn returns(replies: Vec<Result<MarketReply, MarketGatewayError>>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
            })
        }

        fn ok(reply: MarketReply) -> Arc<Self> {
            Self::returns(vec![Ok(reply)])
        }

        fn requests(&self) -> Vec<MarketRequest> {
            self.requests.lock().expect("假网关锁未被毒化").clone()
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl MarketGateway for FakeGateway {
        async fn fetch(&self, request: MarketRequest) -> Result<MarketReply, MarketGatewayError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests
                .lock()
                .expect("假网关锁未被毒化")
                .push(request);
            self.replies
                .lock()
                .expect("假网关锁未被毒化")
                .pop_front()
                .unwrap_or(Err(MarketGatewayError::Unavailable {
                    message: "假网关没有更多预置回包".to_owned(),
                }))
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: Some(TurnId::now()),
            preapproved: false,
        }
    }

    fn reply(data: Value) -> MarketReply {
        MarketReply {
            data,
            as_of: "2026-11-28T02:30:00.000Z".to_owned(),
            stale: false,
            source: "upstream".to_owned(),
        }
    }

    fn snapshot_payload() -> Value {
        json!({
            "snapshots": [
                {
                    "symbol": "AAPL",
                    "name": "Apple Inc.",
                    "currency": "USD",
                    "asset_class": "equity",
                    "price": 245.10,
                    "change": 1.20,
                    "change_percent": 0.49,
                    "previous_close": 243.90,
                    "open": 244.00,
                    "high": 246.00,
                    "low": 243.50,
                    "volume": 55_000_000,
                    "as_of": 1_764_300_000_000_i64,
                }
            ],
            "count": 1
        })
    }

    fn daily_payload() -> Value {
        json!({
            "symbol": "600519.SH",
            "currency": "CNY",
            "timezone": "Asia/Shanghai",
            "price_treatment": "raw",
            "count": 2,
            "data": [
                {
                    "time": 1_759_276_800_000_i64,
                    "open": 1600.0,
                    "high": 1620.0,
                    "low": 1590.0,
                    "close": 1610.0,
                    "volume": 1_200_000,
                },
                {
                    "time": 1_759_363_200_000_i64,
                    "open": 1610.0,
                    "high": 1690.0,
                    "low": 1605.0,
                    "close": 1680.5,
                    "volume": 1_500_000,
                }
            ]
        })
    }

    fn status_payload() -> Value {
        json!({
            "market": "open",
            "afterHours": false,
            "earlyHours": false,
            "serverTime": "2026-11-28T02:30:05.000Z",
            "providers": ["polygon", "tushare"],
        })
    }

    fn registry(gateway: Arc<FakeGateway>) -> ToolRegistry {
        with_market_tools(ToolRegistry::new(), MarketToolsDeps::enabled(gateway))
    }

    fn content(output: &ToolOutput) -> Value {
        serde_json::from_str(&output.content).expect("工具 content 必须是 JSON")
    }

    /// 1：能力门禁——上游未配置时一个行情工具都不注册。
    #[test]
    fn market_tools_are_not_registered_without_the_capability() {
        let registry = with_market_tools(ToolRegistry::new(), MarketToolsDeps::unavailable());
        assert!(registry.is_empty(), "{:?}", registry.specs());
        assert!(!MarketToolsDeps::unavailable().is_available());
        for name in MARKET_TOOL_NAMES {
            assert!(registry.get(name).is_none(), "{name} 不该出现");
        }
    }

    /// 配置了上游 → 恰好三个工具，没有 movers / screener（上游没有这两个接口）。
    #[test]
    fn enabled_capability_registers_exactly_the_read_tools() {
        let registry = with_market_tools(
            ToolRegistry::new(),
            MarketToolsDeps::enabled(FakeGateway::ok(reply(json!({})))),
        );
        assert_eq!(registry.len(), MARKET_TOOL_NAMES.len());
        for name in MARKET_TOOL_NAMES {
            assert!(registry.get(name).is_some(), "{name} 应注册");
        }
        assert!(registry.get("get_market_movers").is_none());
        assert!(registry.get("screen_stocks").is_none());
        assert!(MarketToolsDeps::enabled(FakeGateway::ok(reply(json!({})))).is_available());
    }

    /// schema 里必须真的写着运行时校验的约束：生成端（schemars）与执行端
    /// （`tool_args`）看的是同一份 `parameters`，不是两份手写常量。
    #[test]
    fn schemas_carry_the_constraints_validation_enforces() {
        let daily = ToolSpec::from_schema::<GetDailyPricesArgs>(GET_DAILY_PRICES_TOOL, "");
        let props = &daily.parameters["properties"];
        assert_eq!(props["days"]["minimum"], 1);
        assert_eq!(props["days"]["maximum"], 500);
        assert_eq!(props["symbol"]["maxLength"], 32);
        assert!(
            props["symbol"]["pattern"].is_string(),
            "{}",
            daily.parameters
        );
        assert_eq!(props["start_date"]["pattern"], r"^\d{4}-\d{2}-\d{2}$");
        assert_eq!(props["end_date"]["pattern"], r"^\d{4}-\d{2}-\d{2}$");
        assert_eq!(
            daily.parameters["required"],
            json!(["symbol"]),
            "symbol 必须 required"
        );

        let quote = ToolSpec::from_schema::<GetQuoteArgs>(GET_QUOTE_TOOL, "");
        assert_eq!(quote.parameters["properties"]["symbols"]["maxItems"], 20);
    }

    /// 2：报价成功——文本含价格、涨跌、带时区的时间；artifact 是结构化的。
    #[tokio::test]
    async fn get_quote_summarises_price_change_and_time() {
        let gateway = FakeGateway::ok(reply(snapshot_payload()));
        let registry = registry(Arc::clone(&gateway));
        let tool = registry.get(GET_QUOTE_TOOL).expect("已注册");

        let output = tool
            .call(&ctx(), json!({ "symbols": ["aapl"] }))
            .await
            .expect("报价成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary 是文本");
        assert!(summary.contains("245.10 USD"), "{summary}");
        assert!(summary.contains("+1.20 USD"), "{summary}");
        assert!(summary.contains("+0.49%"), "{summary}");
        assert!(summary.contains("243.90 USD"), "前收要带货币: {summary}");
        assert!(
            summary.contains("2026-11-28T02:30:00.000Z"),
            "数据时间要带时区: {summary}"
        );
        assert!(
            summary.contains("2025-11-28T03:20:00Z"),
            "报价时间不能是裸 epoch: {summary}"
        );
        assert!(
            !summary.contains("1764300000000"),
            "不许出现裸 epoch: {summary}"
        );

        let artifact = &content["artifact"];
        assert_eq!(artifact["type"], "quote");
        assert_eq!(
            artifact["symbol"], "AAPL",
            "单标的报价要给顶层 symbol 供卡片打开 ChartTab: {artifact}"
        );
        assert_eq!(artifact["as_of"], "2026-11-28T02:30:00.000Z");
        assert_eq!(
            artifact["as_of_ts"],
            json!(
                DateTime::parse_from_rfc3339("2026-11-28T02:30:00.000Z")
                    .expect("测试时间合法")
                    .timestamp_millis()
            )
        );
        assert_eq!(artifact["quotes"][0]["symbol"], "AAPL");
        assert_eq!(artifact["quotes"][0]["change_percent"], 0.49);
        assert!(
            artifact.get("all_realtime").is_none(),
            "没有 freshness 的行不该被声明成全实时: {artifact}"
        );
        assert!(output.preview.contains("AAPL"), "{}", output.preview);

        assert_eq!(
            gateway.requests(),
            vec![MarketRequest::Snapshots {
                kind: MarketKind::Stocks,
                symbols: vec!["AAPL".to_owned()],
            }]
        );
    }

    /// 2b：`all_realtime` 只在每行都带 freshness/tier 时给，且与前端
    /// `isLiveRow` 同一判定（测到 live，或声明 realtime）。
    #[tokio::test]
    async fn get_quote_only_claims_all_realtime_when_every_row_is_live() {
        let live = |symbol: &str, tier: &str, label: &str| {
            json!({
                "symbol": symbol,
                "name": symbol,
                "price": 100.0,
                "change_percent": 0.5,
                "currency": "USD",
                "tier": tier,
                "freshness": { "label": label, "measured": label == "live" },
            })
        };
        let payload = |rows: Vec<Value>| reply(json!({ "snapshots": rows }));

        let all_live = FakeGateway::ok(payload(vec![
            live("AAPL", "realtime", "live"),
            live("MSFT", "realtime", "live"),
        ]));
        let artifact = content(
            &registry(Arc::clone(&all_live))
                .get(GET_QUOTE_TOOL)
                .expect("已注册")
                .call(&ctx(), json!({ "symbols": ["AAPL", "MSFT"] }))
                .await
                .expect("报价成功"),
        )["artifact"]
            .clone();
        assert_eq!(artifact["all_realtime"], true, "{artifact}");
        assert!(
            artifact.get("symbol").is_none(),
            "多标的报价不给顶层 symbol，点击仍走工具详情: {artifact}"
        );

        let mixed = FakeGateway::ok(payload(vec![
            live("AAPL", "realtime", "live"),
            live("MSFT", "delayed_15m", "delayed"),
        ]));
        let artifact = content(
            &registry(Arc::clone(&mixed))
                .get(GET_QUOTE_TOOL)
                .expect("已注册")
                .call(&ctx(), json!({ "symbols": ["AAPL", "MSFT"] }))
                .await
                .expect("报价成功"),
        )["artifact"]
            .clone();
        assert_eq!(artifact["all_realtime"], false, "{artifact}");

        // 有一行完全没带 freshness/tier → 不给这个键（前端按行自己判断）。
        let partial = FakeGateway::ok(reply(json!({
            "snapshots": [
                live("AAPL", "realtime", "live"),
                { "symbol": "MSFT", "price": 100.0 },
            ]
        })));
        let artifact = content(
            &registry(Arc::clone(&partial))
                .get(GET_QUOTE_TOOL)
                .expect("已注册")
                .call(&ctx(), json!({ "symbols": ["AAPL", "MSFT"] }))
                .await
                .expect("报价成功"),
        )["artifact"]
            .clone();
        assert!(artifact.get("all_realtime").is_none(), "{artifact}");
    }

    /// 3：空 symbol 列表 → 参数错误，且**不访问**上游。
    #[tokio::test]
    async fn get_quote_rejects_an_empty_symbol_list() {
        let gateway = FakeGateway::ok(reply(snapshot_payload()));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_QUOTE_TOOL)
            .expect("已注册");

        for symbols in [json!([]), json!(["  ", ""])] {
            let err = tool
                .call(&ctx(), json!({ "symbols": symbols }))
                .await
                .expect_err("空 symbols 必须报参数错");
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
            assert!(err.to_string().contains("不能为空"), "{err}");
        }
        assert_eq!(gateway.calls(), 0, "参数不合法时不该打上游");
    }

    /// 4：超过 20 个 symbol → 参数错误（schema 的 `maxItems` 在本层生效）。
    #[tokio::test]
    async fn get_quote_rejects_more_than_twenty_symbols() {
        let gateway = FakeGateway::ok(reply(snapshot_payload()));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_QUOTE_TOOL)
            .expect("已注册");
        let symbols: Vec<String> = (0..=MAX_QUOTE_SYMBOLS)
            .map(|index| format!("S{index}"))
            .collect();

        let err = tool
            .call(&ctx(), json!({ "symbols": symbols }))
            .await
            .expect_err("21 个 symbol 必须报错");
        match err {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("/symbols"), "{message}");
                assert!(message.contains("20"), "{message}");
                assert!(message.contains("maxItems"), "{message}");
            }
            other => panic!("应是 schema 校验错误，得到 {other:?}"),
        }
        assert_eq!(gateway.calls(), 0, "本地拒绝后不该打上游");
    }

    /// 5：会破坏上游 query 的字符（逗号 / & / 空格）在参数层就被拒绝。
    #[tokio::test]
    async fn get_quote_rejects_symbols_with_query_separators() {
        let gateway = FakeGateway::ok(reply(snapshot_payload()));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_QUOTE_TOOL)
            .expect("已注册");

        for symbol in ["AAPL,MSFT", "AAPL&limit=1", "BRK B"] {
            let err = tool
                .call(&ctx(), json!({ "symbols": [symbol] }))
                .await
                .expect_err("非法字符必须报错");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{symbol}: {err:?}"
            );
        }
        assert_eq!(gateway.calls(), 0);
    }

    /// 6：日线成功——日期按上游声明的时区渲染，区间涨跌与 artifact 对得上。
    #[tokio::test]
    async fn get_daily_prices_renders_bars_in_the_upstream_timezone() {
        let gateway = FakeGateway::ok(reply(daily_payload()));
        let registry = registry(Arc::clone(&gateway));
        let tool = registry.get(GET_DAILY_PRICES_TOOL).expect("已注册");

        let output = tool
            .call(
                &ctx(),
                json!({
                    "symbol": "600519.SH",
                    "start_date": "2025-10-01",
                    "end_date": "2025-10-31",
                }),
            )
            .await
            .expect("日线成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary 是文本");
        assert!(summary.contains("时间轴：Asia/Shanghai"), "{summary}");
        assert!(summary.contains("2025-10-01"), "{summary}");
        assert!(summary.contains("收 1680.50"), "{summary}");
        assert!(summary.contains("区间涨跌"), "{summary}");
        assert!(summary.contains("+4.38%"), "{summary}");

        let artifact = &content["artifact"];
        assert_eq!(artifact["type"], "stock_prices");
        assert_eq!(artifact["timezone"], "Asia/Shanghai");
        assert_eq!(artifact["currency"], "CNY");
        assert_eq!(artifact["price_currency"], "CNY");
        assert_eq!(artifact["asset_class"], "equity");
        assert_eq!(artifact["chart_interval"], "daily");
        assert_eq!(artifact["ohlcv"].as_array().map(Vec::len), Some(2));
        // stats 由这 2 根 bar 算出来：1610 → 1680.5 = +4.38%。
        assert_eq!(artifact["stats"]["period_change_pct"], 4.38);
        assert_eq!(artifact["stats"]["period_high"], 1690.0);
        assert_eq!(artifact["stats"]["period_low"], 1590.0);
        assert_eq!(artifact["stats"]["avg_volume"], 1_350_000.0);
        assert!(
            artifact["stats"].get("ma_20").is_none(),
            "2 根 bar 不够 MA20，不能编: {artifact}"
        );

        assert_eq!(
            gateway.requests(),
            vec![MarketRequest::Daily {
                kind: MarketKind::Stocks,
                symbol: "600519.SH".to_owned(),
                from: Some("2025-10-01".to_owned()),
                to: Some("2025-10-31".to_owned()),
            }]
        );
    }

    /// 7：日期格式 / 区间倒置 / `days` 越界 → 参数错误。
    ///
    /// 两条路径都覆盖：`pattern` / `range` 由 schema 校验层拒（`Coded` 且带
    /// JSON Pointer），"格式对但日期不存在"与"区间倒置"仍由业务逻辑拒。
    #[tokio::test]
    async fn get_daily_prices_validates_dates_and_days() {
        let gateway = FakeGateway::ok(reply(daily_payload()));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_DAILY_PRICES_TOOL)
            .expect("已注册");

        let err = tool
            .call(
                &ctx(),
                json!({ "symbol": "AAPL", "start_date": "2026/10/01" }),
            )
            .await
            .expect_err("斜杠日期应由 schema 拒绝");
        match err {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("/start_date"), "{message}");
                assert!(message.contains("pattern"), "{message}");
            }
            other => panic!("应是 schema 校验错误，得到 {other:?}"),
        }

        // 格式对但日期不存在：schema 过，业务逻辑拒。
        let err = tool
            .call(
                &ctx(),
                json!({ "symbol": "AAPL", "start_date": "2026-99-99" }),
            )
            .await
            .expect_err("不存在的日期");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
        assert!(err.to_string().contains("YYYY-MM-DD"), "{err}");

        let err = tool
            .call(
                &ctx(),
                json!({ "symbol": "AAPL", "start_date": "2026-10-31", "end_date": "2026-10-01" }),
            )
            .await
            .expect_err("区间倒置");
        assert!(err.to_string().contains("不能晚于"), "{err}");

        // days 越界：schema 的 minimum / maximum 生效（不再静默夹取）。
        for (days, keyword) in [(99_999, "maximum"), (0, "minimum")] {
            let err = tool
                .call(&ctx(), json!({ "symbol": "AAPL", "days": days }))
                .await
                .expect_err("越界 days 必须拒绝");
            match err {
                ToolError::Coded { code, message } => {
                    assert_eq!(code, "invalid_tool_arguments");
                    assert!(message.contains("/days"), "{message}");
                    assert!(message.contains(keyword), "{message}");
                }
                other => panic!("应是 schema 校验错误，得到 {other:?}"),
            }
        }

        // 边界值 500 仍是合法调用：不该被严格校验误伤。
        tool.call(&ctx(), json!({ "symbol": "AAPL", "days": 500 }))
            .await
            .expect("边界值 500 应通过");
        let requests = gateway.requests();
        assert_eq!(requests.len(), 1);
        match &requests[0] {
            MarketRequest::Daily { from, .. } => {
                let from = from.as_deref().expect("必须给 from");
                assert!(
                    NaiveDate::parse_from_str(from, "%Y-%m-%d").is_ok(),
                    "{from}"
                );
            }
            other => panic!("应是日线请求: {other:?}"),
        }
    }

    /// 7b：`symbol` 的 `pattern` / `maxLength` 与 `required` 由 schema 层拒绝，
    /// 且**一次上游都不打**。
    #[tokio::test]
    async fn get_daily_prices_rejects_bad_symbols_before_the_upstream() {
        let gateway = FakeGateway::ok(reply(daily_payload()));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_DAILY_PRICES_TOOL)
            .expect("已注册");

        for symbol in ["AAPL,MSFT", "AAPL&limit=1", "BRK B"] {
            let err = tool
                .call(&ctx(), json!({ "symbol": symbol }))
                .await
                .expect_err("会破坏 query 的 symbol 必须拒绝");
            match err {
                ToolError::Coded { code, message } => {
                    assert_eq!(code, "invalid_tool_arguments", "{symbol}");
                    assert!(message.contains("/symbol"), "{message}");
                    assert!(message.contains("pattern"), "{message}");
                }
                other => panic!("{symbol}: 应是 schema 校验错误，得到 {other:?}"),
            }
        }

        let long = "A".repeat(33);
        let err = tool
            .call(&ctx(), json!({ "symbol": long }))
            .await
            .expect_err("超过 maxLength 必须拒绝");
        match err {
            ToolError::Coded { message, .. } => {
                assert!(message.contains("/symbol"), "{message}");
                assert!(message.contains("maxLength"), "{message}");
            }
            other => panic!("应是 maxLength 错误，得到 {other:?}"),
        }

        let err = tool
            .call(&ctx(), json!({}))
            .await
            .expect_err("缺 symbol 必须拒绝");
        match err {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("required"), "{message}");
            }
            other => panic!("应是 required 错误，得到 {other:?}"),
        }

        assert_eq!(gateway.calls(), 0, "本地校验失败后不该打上游");
    }

    /// 8：市场概览成功——市场状态 + 指数行都在，artifact 两块齐全。
    #[tokio::test]
    async fn get_market_overview_combines_status_and_indexes() {
        let indexes = json!({
            "snapshots": [
                {
                    "symbol": "GSPC",
                    "name": "S&P 500",
                    "asset_class": "index",
                    "price": 6845.20,
                    "change": -12.40,
                    "change_percent": -0.18,
                }
            ],
            "count": 1
        });
        let gateway = FakeGateway::returns(vec![Ok(reply(indexes)), Ok(reply(status_payload()))]);
        let registry = registry(Arc::clone(&gateway));
        let tool = registry.get(GET_MARKET_OVERVIEW_TOOL).expect("已注册");

        let output = tool.call(&ctx(), json!({})).await.expect("概览成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary 是文本");
        assert!(summary.contains("市场状态：open"), "{summary}");
        assert!(
            summary.contains("上游服务器时间：2026-11-28T02:30:05Z"),
            "{summary}"
        );
        assert!(summary.contains("数据源：polygon/tushare"), "{summary}");
        assert!(summary.contains("GSPC S&P 500"), "{summary}");
        assert!(summary.contains("6,845.20"), "{summary}");

        let artifact = &content["artifact"];
        assert_eq!(artifact["type"], "market_overview");
        assert_eq!(artifact["region"], "us");
        assert_eq!(artifact["date"], "2026-11-28");
        assert_eq!(artifact["indices"]["type"], "market_indices");
        let gspc = &artifact["indices"]["indices"]["GSPC"];
        assert_eq!(gspc["name"], "S&P 500");
        assert_eq!(gspc["ohlcv"][0]["close"], 6845.2);
        assert_eq!(gspc["ohlcv"][0]["date"], "2026-11-28");
        assert_eq!(gspc["stats"]["period_change_pct"], -0.18);
        // 板块没有上游接口：形状在，行数为 0（前端 hasSectors=false）。
        assert_eq!(artifact["sectors"]["type"], "sector_performance");
        assert_eq!(
            artifact["sectors"]["sectors"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(artifact["status"]["data"]["market"], "open");

        assert_eq!(
            gateway.requests(),
            vec![
                MarketRequest::Snapshots {
                    kind: MarketKind::Indexes,
                    symbols: OVERVIEW_INDEX_SYMBOLS
                        .iter()
                        .map(|symbol| (*symbol).to_owned())
                        .collect(),
                },
                MarketRequest::MarketStatus,
            ]
        );
    }

    /// 9：降级数据要说清楚（stale 不能伪装成最新）。
    #[tokio::test]
    async fn stale_replies_are_labelled_as_stale_cache() {
        let mut stale = reply(snapshot_payload());
        stale.stale = true;
        stale.source = "stale_cache".to_owned();
        let gateway = FakeGateway::ok(stale);
        let tool = registry(Arc::clone(&gateway))
            .get(GET_QUOTE_TOOL)
            .expect("已注册");

        let output = tool
            .call(&ctx(), json!({ "symbols": ["AAPL"] }))
            .await
            .expect("降级也是成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary");
        assert!(summary.contains("过期缓存"), "{summary}");
        assert!(summary.contains("2026-11-28T02:30:00.000Z"), "{summary}");
        assert_eq!(content["artifact"]["stale"], true);
        assert_eq!(content["artifact"]["source"], "stale_cache");
    }

    /// 10：上游 503 / 429 / 4xx → 稳定的 `market_*` 工具错误（不是 500、不 panic）。
    #[tokio::test]
    async fn upstream_failures_become_stable_tool_errors() {
        let cases = [
            (
                MarketGatewayError::Unavailable {
                    message: "上游不可达或超时".to_owned(),
                },
                "market_upstream_unavailable",
                "稍后重试",
            ),
            (
                MarketGatewayError::RateLimited {
                    retry_after_secs: 10,
                },
                "market_upstream_rate_limited",
                "10 秒",
            ),
            (
                MarketGatewayError::Rejected { status: 404 },
                "market_upstream_rejected",
                "HTTP 404",
            ),
        ];
        for (error, code, needle) in cases {
            let gateway = FakeGateway::returns(vec![Err(error)]);
            let tool = registry(gateway).get(GET_QUOTE_TOOL).expect("已注册");
            let err = tool
                .call(&ctx(), json!({ "symbols": ["AAPL"] }))
                .await
                .expect_err("上游失败必须是工具错误");
            assert!(!matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
            let message = err.to_string();
            assert!(message.contains(code), "{message}");
            assert!(message.contains(needle), "{message}");
        }
    }

    /// 11：概览只挂了一半（状态取不到）时，指数仍然返回，并写明缺哪块。
    #[tokio::test]
    async fn overview_returns_the_other_half_when_one_upstream_call_fails() {
        let gateway = FakeGateway::returns(vec![
            Ok(reply(
                json!({ "snapshots": [ { "symbol": "GSPC", "price": 6845.20 } ] }),
            )),
            Err(MarketGatewayError::RateLimited {
                retry_after_secs: 10,
            }),
        ]);
        let tool = registry(gateway)
            .get(GET_MARKET_OVERVIEW_TOOL)
            .expect("已注册");
        let output = tool
            .call(&ctx(), json!({}))
            .await
            .expect("一半数据也要返回");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary");
        assert!(summary.contains("GSPC"), "{summary}");
        assert!(summary.contains("市场状态：取不到"), "{summary}");
        assert!(summary.contains("10 秒"), "{summary}");
        assert!(content["artifact"]["status"].is_null());
    }

    /// 12：概览两块都失败 → 工具错误（而不是空概览）。
    #[tokio::test]
    async fn overview_fails_when_both_upstream_calls_fail() {
        let gateway = FakeGateway::returns(vec![
            Err(MarketGatewayError::Unavailable {
                message: "超时".to_owned(),
            }),
            Err(MarketGatewayError::Unavailable {
                message: "超时".to_owned(),
            }),
        ]);
        let tool = registry(gateway)
            .get(GET_MARKET_OVERVIEW_TOOL)
            .expect("已注册");
        let err = tool
            .call(&ctx(), json!({}))
            .await
            .expect_err("全失败要报错");
        assert!(
            err.to_string().contains("market_upstream_unavailable"),
            "{err}"
        );
    }

    /// 合并多个 symbol 时去重并保留顺序；指数走 indexes 路径段。
    #[tokio::test]
    async fn symbols_are_deduped_and_indexes_use_the_index_path() {
        let gateway = FakeGateway::ok(reply(json!({ "snapshots": [] })));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_QUOTE_TOOL)
            .expect("已注册");
        tool.call(
            &ctx(),
            json!({ "symbols": ["gspc", "GSPC", "ixic"], "market": "indexes" }),
        )
        .await
        .expect("指数报价");
        assert_eq!(
            gateway.requests(),
            vec![MarketRequest::Snapshots {
                kind: MarketKind::Indexes,
                symbols: vec!["GSPC".to_owned(), "IXIC".to_owned()],
            }]
        );
    }

    /// 千分位 / 金额格式的边界（0、负数、没有货币码）。
    #[test]
    fn money_and_change_formatting() {
        assert_eq!(group_thousands("1234567.50"), "1,234,567.50");
        assert_eq!(group_thousands("-1234.00"), "-1,234.00");
        assert_eq!(group_thousands("999"), "999");
        assert_eq!(fmt_money(1680.5, Some("CNY")), "1,680.50 CNY");
        assert_eq!(fmt_money(0.0, None), "0.00");
        assert_eq!(format_sign(-12.4, Some("USD")), "-12.40 USD");
        assert_eq!(format_epoch_ms(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(format_epoch_ms(i64::MAX), None, "越界时间戳不硬编");
    }

    fn overview_payload() -> Value {
        json!({
            "type": "company_overview",
            "symbol": "AAPL",
            "name": "Apple Inc.",
            "currency": "USD",
            "assetClass": "equity",
            "quote": {
                "price": 245.10,
                "change": 1.20,
                "changePct": 0.49,
                "previousClose": 243.90,
                "yearHigh": 260.0,
                "yearLow": 200.0,
                "marketCap": 3_700_000_000_000_i64,
                "pe": 35.2,
                "as_of_local": "2026-11-28T02:30:00.000-05:00"
            },
            "quarterlyFundamentals": [
                {
                    "period": "2026/Q2",
                    "date": "2026-06-30",
                    "revenue": 85_777_000_000_i64,
                    "netIncome": 21_448_000_000_i64,
                    "epsDiluted": 1.40,
                    "grossMargin": 0.46,
                    "netMargin": 0.25
                },
                {
                    "period": "2026/Q3",
                    "date": "2026-09-30",
                    "revenue": 94_930_000_000_i64,
                    "netIncome": 14_736_000_000_i64,
                    "epsDiluted": 0.97,
                    "grossMargin": 0.46,
                    "netMargin": 0.155
                }
            ],
            "cashFlow": [{
                "period": "2026/Q3",
                "operatingCashFlow": 26_800_000_000_i64,
                "freeCashFlow": 24_000_000_000_i64
            }],
            "performance": {"1D": 0.49},
            "profile": {"industry": "Consumer Electronics", "country": "US", "employees": 164_000}
        })
    }

    fn analyst_payload() -> Value {
        json!({
            "symbol": "AAPL",
            "currency": "USD",
            "priceTargets": {
                "targetConsensus": 260.0,
                "targetLow": 220.0,
                "targetHigh": 300.0,
                "asOf": "2026-11-20",
                "sampleSize": 30
            },
            "grades": [{
                "date": "2026-11-01",
                "action": "upgrade",
                "firm": "Example Securities",
                "rating": "Buy"
            }],
            "count": 1
        })
    }

    /// `get_company_overview` 一次调用合并概览 + 分析师，摘要与 artifact 都有数据。
    #[tokio::test]
    async fn company_overview_merges_quote_financials_and_analyst() {
        let gateway = FakeGateway::returns(vec![
            Ok(reply(overview_payload())),
            Ok(reply(analyst_payload())),
        ]);
        let tool = registry(Arc::clone(&gateway))
            .get(GET_COMPANY_OVERVIEW_TOOL)
            .expect("已注册");
        let output = tool
            .call(&ctx(), json!({"symbol": "aapl"}))
            .await
            .expect("公司概览成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary");
        assert!(summary.contains("245.10 USD"), "{summary}");
        assert!(summary.contains("2026/Q3"), "{summary}");
        assert!(summary.contains("营收 94,930,000,000.00 USD"), "{summary}");
        assert!(summary.contains("一致目标价 260.00 USD"), "{summary}");
        assert!(summary.contains("upgrade"), "{summary}");

        let artifact = &content["artifact"];
        assert_eq!(artifact["type"], "company_overview");
        assert_eq!(artifact["currency"], "USD");
        assert_eq!(
            artifact["financials"]["quarterly"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(
            artifact["earnings"]["periods"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(
            artifact["analyst"]["priceTargets"]["targetConsensus"],
            260.0
        );
        assert_eq!(artifact["fallbacks"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            gateway.requests(),
            vec![
                MarketRequest::Overview {
                    symbol: "AAPL".to_owned()
                },
                MarketRequest::AnalystData {
                    symbol: "AAPL".to_owned()
                },
            ]
        );
    }

    /// 分析师块失败不影响概览；fallback 要写明来源与原因。
    #[tokio::test]
    async fn company_overview_reports_a_failed_analyst_block() {
        let gateway = FakeGateway::returns(vec![
            Ok(reply(overview_payload())),
            Err(MarketGatewayError::Unavailable {
                message: "评级上游超时".to_owned(),
            }),
        ]);
        let tool = registry(Arc::clone(&gateway))
            .get(GET_COMPANY_OVERVIEW_TOOL)
            .expect("已注册");
        let content = content(
            &tool
                .call(&ctx(), json!({"symbol": "AAPL"}))
                .await
                .expect("概览本身成功"),
        );
        let summary = content["summary"].as_str().expect("summary");
        assert!(summary.contains("分析师：取不到"), "{summary}");
        let fallbacks = content["artifact"]["fallbacks"]
            .as_array()
            .expect("fallbacks");
        assert!(
            fallbacks.iter().any(|note| note["source"] == "analyst-data"
                && note["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("超时"))),
            "{fallbacks:?}"
        );
    }

    /// 概览上游失败 → 整体报错（不拿空对象冒充成功）。
    #[tokio::test]
    async fn company_overview_fails_when_overview_is_unavailable() {
        let gateway = FakeGateway::returns(vec![
            Err(MarketGatewayError::Unavailable {
                message: "超时".to_owned(),
            }),
            Ok(reply(analyst_payload())),
        ]);
        let tool = registry(gateway)
            .get(GET_COMPANY_OVERVIEW_TOOL)
            .expect("已注册");
        let err = tool
            .call(&ctx(), json!({"symbol": "AAPL"}))
            .await
            .expect_err("概览失败必须报错");
        assert!(
            err.to_string().contains("market_upstream_unavailable"),
            "{err}"
        );
    }

    /// `get_earnings` 复用 overview 的季度财务，并支持按 period 选一期。
    #[tokio::test]
    async fn earnings_selects_a_period_and_flags_missing_consensus() {
        let gateway = FakeGateway::ok(reply(overview_payload()));
        let tool = registry(Arc::clone(&gateway))
            .get(GET_EARNINGS_TOOL)
            .expect("已注册");
        let content = content(
            &tool
                .call(&ctx(), json!({"symbol": "AAPL", "period": "2026Q3"}))
                .await
                .expect("earnings 成功"),
        );
        let artifact = &content["artifact"];
        assert_eq!(artifact["type"], "earnings");
        assert_eq!(artifact["periods"].as_array().map(Vec::len), Some(1));
        assert_eq!(artifact["periods"][0]["period"], "2026/Q3");
        assert!(artifact["beat_miss"].is_null());
        assert!(artifact["guidance"].is_null());
        assert!(
            artifact["fallbacks"]
                .as_array()
                .expect("fallbacks")
                .iter()
                .any(|note| note["source"] == "consensus")
        );
        assert_eq!(
            gateway.requests(),
            vec![MarketRequest::Overview {
                symbol: "AAPL".to_owned()
            }]
        );
    }

    /// 没有季度财务时 `get_earnings` 明确报 `earnings_unavailable`，不是空成功。
    #[tokio::test]
    async fn earnings_reports_an_explicit_error_without_financials() {
        let gateway = FakeGateway::ok(reply(json!({
            "type": "company_overview",
            "symbol": "002371.SZ",
            "currency": "CNY",
            "quote": {"price": 400.0}
        })));
        let tool = registry(gateway).get(GET_EARNINGS_TOOL).expect("已注册");
        let err = tool
            .call(&ctx(), json!({"symbol": "002371.SZ"}))
            .await
            .expect_err("没有财务必须报错");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "earnings_unavailable"),
            "{err:?}"
        );
    }
}

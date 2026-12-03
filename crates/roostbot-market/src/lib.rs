//! 原生行情数据源：东方财富为主，腾讯 / 新浪为备源。
//!
//! 这个 crate 是**数据源**，不是行情库：每次调用都去上游取当前值，最多在
//! 进程内留一个很短的 TTL 缓存（见 [`EastmoneyProvider`]）。它存在的原因：
//! `ROOSTBOT_MARKET_BASE_URL` 未配置时，行情页 / 行情工具不该整块 503。
//!
//! ## 多源与熔断
//!
//! 报价走 [`SourceChain`]：默认 `eastmoney → tencent → sina`，任一源成功即
//! 返回，响应里的 `source` 是实际来源；每源一个 [`CircuitBreaker`]，429 / 403
//! 立即打开，连续 3 次失败也打开，冷却 30s 后放一个探测请求。面板因单一源被
//! 限流而空白是这个链要解决的问题。
//!
//! 分时 / 日线 / K 线 / 搜索 / 面板 F10 仍只有东财（腾讯 / 新浪的等价接口
//! 口径不同，见 [`multisource`] 的模块文档）：那些能力在源链里是单源，失败时
//! 由东财自己的 TTL 缓存降级为 `stale`。
//!
//! ## 形状
//!
//! 所有方法返回与代理层 `Shape::Envelope` 完全一致的信封：
//! `{ data, as_of, stale, source }`。`source` 取 `eastmoney` / `tencent` /
//! `sina` / `cache` / `stale_cache`。`data` 里是**前端 / 工具已经按代理层写好的
//! 内层形状**（见 `docs/design/market-data.md` 的对照表）。
//!
//! ## 时间
//!
//! 信封 `as_of` 与行内 `*_iso` 一律 RFC 3339 且带交易所时区
//! （美股 `America/New_York`、A 股 `Asia/Shanghai`、港股 `Asia/Hong_Kong`）。
//! 图表的 `time` / 快照行的 `as_of` 保留 Unix 毫秒：那是前端协议
//! （`utcMsToChartSec`）定义的单位，换成字符串会让 `lib/bars/*` 直接算错。
//!
//! ## 开关
//!
//! - `ROOSTBOT_MARKET_SOURCES=tencent,sina,eastmoney`：覆盖报价源顺序；
//!   取值只有 `eastmoney` / `tencent` / `sina`，非法值在启动时报错。
//! - `ROOSTBOT_MARKET_NO_PROXY=1`：让 reqwest 忽略环境里的 `HTTPS_PROXY` 等，
//!   直连上游（默认跟随环境）。
//! - `ROOSTBOT_MARKET_DISABLED=1` 在 API 层判定（能力位），见
//!   `roostbot-api::routes::features`。

pub mod cache;
// 东财 clist（全市场 / 板块列表）的纯解析与聚合（ADR 0019 的 A 股聚合端点）。
pub mod clist;
// 组合风险（年化波动 / 最大回撤 / Sharpe / Beta / 集中度 / 相关矩阵）：
// 纯函数、无 IO（ADR 0019 §5 / #172）。
pub mod combo_risk;
pub mod eastmoney;
pub mod error;
pub mod fmp;
pub mod ginlix;
// 技术指标（纯函数、无 IO）：MA/EMA/MACD/KDJ/RSI/BOLL/ATR/OBV + 量比 / 换手率 /
// 振幅 + 日线→周 / 月线重采样。口径写在模块文档里（ADR 0019 §6）。
pub mod indicators;
pub mod multisource;
pub mod panels;
pub mod parse;
// 东财 push2ex（涨停 / 跌停 / 炸板 / 昨日涨停池、盘口异动）的客户端与解析
// （ADR 0030 的 P1-A）。
pub mod push2ex;
pub mod quote;
pub mod routing;
pub mod secid;
pub mod sina;
pub(crate) mod symbols;
pub mod tencent;
pub mod transport;
pub mod yfinance;

pub use clist::{RankField, RankOrder, SectorKind};
pub use eastmoney::{EastmoneyConfig, EastmoneyProvider, ProviderHealth};
pub use error::MarketError;
pub use multisource::{
    BreakerConfig, ChainConfig, CircuitBreaker, QuoteAdapter, QuoteSourceKind, SOURCES_ENV,
    SourceChain, SourceHealth, default_source_order, parse_source_order,
};
pub use push2ex::{
    ClockFn, DEFAULT_UNUSUAL_LIMIT, LimitPoolKind, MAX_UNUSUAL_LIMIT, Push2exClient, Push2exConfig,
    UnusualKind,
};
pub use quote::{Quote, QuoteBatch};
pub use secid::SecId;
pub use transport::{HttpResponse, HttpTransport, ReqwestTransport, no_proxy_enabled};

use async_trait::async_trait;
use serde_json::Value;

/// 快照接口的标的类别（对应 `/snapshots/{stocks|indexes}`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    Stocks,
    Indexes,
}

impl SnapshotKind {
    /// 路由段名（`stocks` / `indexes`）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stocks => "stocks",
            Self::Indexes => "indexes",
        }
    }

    /// 从路由段名解析。
    #[must_use]
    pub fn from_segment(raw: &str) -> Option<Self> {
        match raw {
            "stocks" => Some(Self::Stocks),
            "indexes" => Some(Self::Indexes),
            _ => None,
        }
    }

    /// 解析 secid 时使用的标的类别。
    #[must_use]
    pub const fn instrument(self) -> InstrumentKind {
        match self {
            Self::Stocks => InstrumentKind::Stock,
            Self::Indexes => InstrumentKind::Index,
        }
    }
}

/// 单个标的的类别（`/intraday`、`/daily`、`/bars` 用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstrumentKind {
    Stock,
    Index,
}

impl InstrumentKind {
    /// 路由段名（`stocks` / `indexes`）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stock => "stocks",
            Self::Index => "indexes",
        }
    }

    /// 从路由段名解析。
    #[must_use]
    pub fn from_segment(raw: &str) -> Option<Self> {
        match raw {
            "stocks" => Some(Self::Stock),
            "indexes" => Some(Self::Index),
            _ => None,
        }
    }

    /// 快照行里的 `asset_class`（前端用来区分"点位"与"价格"）。
    #[must_use]
    pub const fn asset_class(self) -> &'static str {
        match self {
            Self::Stock => "equity",
            Self::Index => "index",
        }
    }
}

/// `GET /api/v1/market-data/bars/{instrument}` 的查询。
#[derive(Debug, Clone, Default)]
pub struct BarsQuery {
    /// 协议 schema：`ohlcv-1m` / `ohlcv-5m` / … / `ohlcv-1d`。
    pub schema: String,
    /// 只要严格新于这个 epoch-ms 的记录（增量轮询）。
    pub after: Option<i64>,
    /// 最多返回多少根；`None` 由 provider 决定（默认 300）。
    pub limit: Option<u32>,
}

/// 一个行情数据源。实现方自己负责 HTTP、缓存与降级。
///
/// 方法返回的信封形状与 `roostbot-api::market::proxy` 一致
/// （`{data, as_of, stale, source}`），这样上层路由与行情工具不需要区分
/// "上游代理"和"原生数据源"。
#[async_trait]
pub trait MarketProvider: Send + Sync + std::fmt::Debug {
    /// 市场状态（开市 / 盘前 / 盘后）。`data` 形状见前端 `MarketStatusData`。
    async fn market_status(&self) -> Result<Value, MarketError>;

    /// 批量快照。`data = {as_of, snapshots: [...], count}`。
    async fn snapshots(&self, kind: SnapshotKind, symbols: &[String])
    -> Result<Value, MarketError>;

    /// 分时。`data = {symbol, interval, timezone, currency, count, data: [...]}`。
    async fn intraday(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        interval: &str,
    ) -> Result<Value, MarketError>;

    /// 日线。`data = {symbol, currency, timezone, price_treatment, count, data: [...]}`。
    async fn daily(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        days: u32,
    ) -> Result<Value, MarketError>;

    /// CMDP 渐进式 K 线。`data = {series: {header, records}, page, cache}`。
    async fn bars(&self, instrument: &str, query: &BarsQuery) -> Result<Value, MarketError>;

    /// 逐笔成交。`data = {symbol, as_of, count, volume_unit, details: [{time,
    /// price, volume, side?}]}`。
    ///
    /// `time` 是 Unix 毫秒（与 K 线的 `time` 同一单位），`side` 取
    /// `sell` / `buy` / `neutral`，拿不到方向时省略。`volume_unit` 说明量的单位：
    /// A 股是 `lot`（手），美股 / 港股是 `share`（股）。
    ///
    /// 当日没有成交（停牌 / 非交易日）时返回 `count: 0` 的空数组，**不是错误**；
    /// 未知标的仍然是 [`MarketError::NotFound`]。
    async fn details(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        limit: u32,
    ) -> Result<Value, MarketError>;

    /// 标的搜索。`data = {query, results: [...], count}`。
    async fn search(&self, query: &str, limit: usize) -> Result<Value, MarketError>;

    /// 带日期范围的日线（`from` / `to` 是 `YYYY-MM-DD`，含首尾）。
    ///
    /// `/daily/*?from=&to=` 与行情工具的 `get_daily_prices` 用它；只要最近 N 根
    /// 时用 [`MarketProvider::daily`]。
    async fn daily_range(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError>;

    /// 一批标的的名称（`POST /stocks/names`）。查不到的标的静默跳过。
    async fn names(&self, symbols: &[String]) -> Result<Value, MarketError>;

    /// 本实例观察到的数据源健康度（多源链会带上每源的熔断 / 指标）。
    fn health(&self) -> ProviderHealth;

    /// 公司概览：报价 + 公司资料 + 关键财务字段。
    ///
    /// 形状按前端 `CompanyOverviewArtifact`：顶层 `{type, symbol, name, nameEn,
    /// nameLocal, currency, reportedCurrency, assetClass, quote, performance,
    /// quarterlyFundamentals, cashFlow, profile}`。拿不到的块直接省略。
    async fn overview(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError>;

    /// 分析师评级与目标价：`{priceTargets, grades, count}`。
    ///
    /// 数据源不覆盖的标的返回 [`MarketError::Unavailable`]（API 501），
    /// 而不是 `{grades: []}`——空数组会被读成"没有分析师覆盖"。
    async fn analyst_data(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError>;

    /// 财报日历：`{data: [{symbol, date, ...}], count}`。
    ///
    /// 没有稳定数据源时返回 [`MarketError::Unavailable`]（API 501），
    /// **不返回空数组**（那等于说"这段时间没有财报"）。
    async fn earnings_calendar(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError>;

    // -------------------------------------------------------------- A 股聚合
    //
    // ADR 0019 的四个 `/market-data/ashare/*` 端点。默认实现是"该数据源
    // 不提供此能力"（API 501），只有东财（及其源链的 primary）实现真正的
    // 聚合；测试注入的假 provider 可以只实现 MarketProvider 的其它方法。
    //
    // 返回值就是端点响应体（`{as_of, stale, source, ...}`），不走代理层的
    // `{data, …}` 信封：聚合结果本身就是前端读的对象。

    /// 全市场涨跌分布：`{total, up, down, flat, limit_up, limit_down,
    /// temperature, distribution, as_of, stale, source}`。
    async fn ashare_breadth(&self) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    /// 全市场排行：`{field, order, items, as_of, stale, source}`。
    async fn ashare_rank(
        &self,
        _field: RankField,
        _order: RankOrder,
        _limit: usize,
    ) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    /// 行业 / 概念板块：`{kind, items, as_of, stale, source}`。
    async fn ashare_sectors(&self, _kind: SectorKind, _limit: usize) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    /// 放量榜：`{days, items, as_of, stale, source}`。
    async fn ashare_volume_surge(&self, _days: u32, _limit: usize) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    // ------------------------------------------------------- A 股 push2ex（P1-A）
    //
    // ADR 0030 的涨停池 / 盘口异动。和上面的聚合一样返回**扁平**响应体
    // （`{as_of, stale, source, …}`，不套 `{data, …}` 信封），因为响应体本身
    // 就是前端读的对象。`kind` / 类型的查询参数解析与 400 校验在 API 层。

    /// 涨停 / 跌停 / 炸板池：`{as_of, stale, source, kind, date, requested_date,
    /// count, items}`。`kind` 只接受 [`LimitPoolKind::Up`] / `Down` / `Broken`
    /// （[`LimitPoolKind::Previous`] 是内部值，传进来按 [`MarketError::Invalid`] 处理）。
    async fn ashare_limit_pools(&self, _kind: LimitPoolKind) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    /// 昨日涨停池（含今日表现）：`{as_of, stale, source, kind:"previous", date,
    /// requested_date, count, items}`。
    ///
    /// **只给情绪指标用，不是对外端点**：API 不暴露这条路径，别直接返回给前端。
    async fn ashare_yesterday_limit_up_pool(&self) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    /// 盘口异动：`{as_of, stale, source, types, count, items}`；`kinds` 为空 =
    /// 全部类型。`limit` 的合法性（1..=200）由 API 层校验。
    async fn ashare_unusual(
        &self,
        _kinds: &[UnusualKind],
        _limit: usize,
    ) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }

    /// 组合风险：`{window, benchmark, weights, items, portfolio, concentration,
    /// matrix, as_of, stale, source}`（ADR 0019 §5）。
    ///
    /// `weights` 是调用方校验并归一化后的权重；对齐后历史不足
    /// [`combo_risk::MIN_HISTORY_DAYS`] 时返回
    /// [`MarketError::InsufficientHistory`]（API 层 → 422）。
    async fn ashare_combo_risk(
        &self,
        _symbols: &[String],
        _weights: &[f64],
        _days: u32,
        _benchmark: &str,
    ) -> Result<Value, MarketError> {
        Err(ashare_unavailable())
    }
}

/// 数据源没有 A 股聚合能力时的稳定错误（API → 501 + `ashare_unavailable`）。
#[must_use]
pub fn ashare_unavailable() -> MarketError {
    MarketError::Unavailable {
        code: "ashare_unavailable",
        message: "该数据源不提供 A 股全市场聚合数据".to_owned(),
    }
}

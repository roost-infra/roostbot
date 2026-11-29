//! 东方财富 **push2ex**：涨停池 / 跌停池 / 炸板池 / 昨日涨停池 / 盘口异动。
//!
//! ADR 0030（#173）的客户端层。push2ex 是未文档化的私有接口（`https://push2ex.
//! eastmoney.com`，`ut=7eea3edcaed734bea9cbfc24409ed989` 是公开固定值），形状
//! 全部来自 2026-11-29 的实测录制（`tests/fixtures/push2ex/`）。上游再变只改
//! 这个文件，`MarketProvider` 的端点形状不动。
//!
//! ## 已核实的上游事实
//!
//! - 池子：`getTopicZTPool` / `getTopicDTPool` / `getTopicZBPool` /
//!   `getYesterdayZTPool`，`dpt=wz.ztzt`，`Pageindex` 从 0 起、`pagesize` 分页，
//!   `data.tc` 是总数、`data.pool` 是行数组、`data.qdate` 是**实际数据日**。
//!   `date=YYYYMMDD` 必填：不传回 `{"rc":102,"data":null}`；非交易日 / 盘前请求
//!   "当天"时上游自行回退到最近交易日（实测 2026-11-29 周日 → `qdate=20261127`）。
//! - 盘口异动：`getAllStockChanges?type=<逗号分隔类型码>&pageindex=&pagesize=`
//!   `&dpt=wzchanges`，`data.allstock[] = {tm,c,m,n,t,i}`，按 `tm` 倒序。`i` 的
//!   格式**按类型而异**，因此只透传原始字符串，不猜语义。
//! - 单位：价格 / 1000；`fbt/lbt/yfbt/tm` 是 HHMMSS；`amount/fund/ltsz/tshare`
//!   为元；`hs/zf/zdp` 是百分数；`zttj = {days,ct}`。
//!
//! ## 本层职责
//!
//! - **单源熔断**：直接复用 [`crate::multisource::CircuitBreaker`]（429/403 立即
//!   打开、连续 3 次失败打开、冷却 30s、半开只放一个探测、探测失败冷却翻倍封顶
//!   300s），不复制状态机。
//! - **缓存与降级**：复用 `cache::TtlCache`。交易时段（Asia/Shanghai
//!   工作日 09:15–11:30 / 13:00–15:00）TTL 30s，其余 300s。上游失败且有过期条目
//!   → `stale:true` + `source:"stale_cache"` + 原 `as_of`；没有则按
//!   [`MarketError`] 分类返回。
//! - **日期回退**：每次请求都带 `date=今天（Asia/Shanghai）`；`rc!=0` /
//!   `data:null` 时按自然日向前回退（最多 7 天），仍无数据 → [`MarketError::Upstream`]。
//!   历史日期不请求上游（上游不提供）。
//! - **`as_of`**：`qdate` 当日 15:00+08:00；若 `qdate` 是今天且未到 15:00，用抓取
//!   时刻。缓存命中保留首次计算的值。
//!
//! ## 对外形状
//!
//! [`Push2exClient`] 返回**扁平**响应体（与端点响应体一致，不套 `{data,…}` 信封），
//! 由 `MarketProvider` 的三个 `ashare_*` 方法原样交给 API 层。所有方法都不 panic。

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc, Weekday};
use serde_json::{Value, json};

use crate::cache::TtlCache;
use crate::clist::symbol_for;
use crate::eastmoney::DEFAULT_RETRY_AFTER_SECS;
use crate::error::MarketError;
use crate::multisource::{Admission, BreakerConfig, CircuitBreaker, QuoteSourceKind, SourceHealth};
use crate::parse::{CN_TZ, rfc3339_in, round_to};
use crate::transport::HttpTransport;

/// push2ex 基地址（不带尾部 `/`）。
pub const PUSH2EX_BASE_URL: &str = "https://push2ex.eastmoney.com";
/// 公开固定 `ut`（2026-11 实测，无需 key）。
pub const PUSH2EX_UT: &str = "7eea3edcaed734bea9cbfc24409ed989";
/// 池子接口的 `dpt`。
pub const POOL_DPT: &str = "wz.ztzt";
/// 盘口异动接口的 `dpt`。
pub const UNUSUAL_DPT: &str = "wzchanges";
/// 池子单页大小（ADR 0030 钉死）。
pub const POOL_PAGE_SIZE: usize = 1000;
/// 池子最多翻多少页（防御上游异常 `tc`）。
pub const MAX_POOL_PAGES: usize = 20;
/// 请求"今天"无数据时最多向前回退多少个自然日。
pub const MAX_FALLBACK_DAYS: i64 = 7;
/// 交易时段的缓存 TTL。
pub const TRADING_TTL: Duration = Duration::from_secs(30);
/// 非交易时段的缓存 TTL。
pub const OFF_HOURS_TTL: Duration = Duration::from_secs(300);
/// 盘口异动默认条数。
pub const DEFAULT_UNUSUAL_LIMIT: usize = 50;
/// 盘口异动条数上限（与 ADR 的端点契约一致）。
pub const MAX_UNUSUAL_LIMIT: usize = 200;

/// 响应里的数据源名（与 P0 的东财 provider 一致）。
const SOURCE: &str = "eastmoney";
/// 上午交易时段（09:15:00）的秒数。
const SESSION_AM_START: u32 = 9 * 3600 + 15 * 60;
/// 上午交易时段结束（11:30:00）的秒数。
const SESSION_AM_END: u32 = 11 * 3600 + 30 * 60;
/// 下午交易时段（13:00:00）的秒数。
const SESSION_PM_START: u32 = 13 * 3600;
/// 下午交易时段结束（15:00:00）的秒数，含收盘瞬间。
const SESSION_PM_END: u32 = 15 * 3600;

/// 进程时钟（生产用 `Utc::now`，测试注入固定时刻）。
pub type ClockFn = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// 池子种类。
///
/// 外部端点只接受 `up` / `down` / `broken`（见 [`LimitPoolKind::parse`]）；
/// [`LimitPoolKind::Previous`] 是昨日涨停池，只给情绪指标内部用，不对外暴露。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LimitPoolKind {
    /// 涨停池。
    Up,
    /// 跌停池。
    Down,
    /// 炸板池。
    Broken,
    /// 昨日涨停池（含今日表现）。内部值，不对外端点暴露。
    Previous,
}

impl LimitPoolKind {
    /// 响应 `kind` 字段与日志里的名字。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Broken => "broken",
            Self::Previous => "previous",
        }
    }

    /// 解析**对外**取值（`up` / `down` / `broken`，大小写不敏感、去空白）。
    ///
    /// `previous` 是内部值，这里返回 `None`（API 层转 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "up" => Some(Self::Up),
            "down" => Some(Self::Down),
            "broken" => Some(Self::Broken),
            _ => None,
        }
    }

    /// 是否是对外端点可用的种类。
    #[must_use]
    pub const fn is_external(self) -> bool {
        !matches!(self, Self::Previous)
    }

    /// 上游端点名。
    const fn endpoint(self) -> &'static str {
        match self {
            Self::Up => "getTopicZTPool",
            Self::Down => "getTopicDTPool",
            Self::Broken => "getTopicZBPool",
            Self::Previous => "getYesterdayZTPool",
        }
    }

    /// 上游 `sort` 参数（ADR 0030 实测：跌停按封单额、昨日池按昨日涨跌幅）。
    const fn sort(self) -> &'static str {
        match self {
            Self::Down => "fund:asc",
            Self::Previous => "zs:desc",
            Self::Up | Self::Broken => "fbt:asc",
        }
    }
}

impl fmt::Display for LimitPoolKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 盘口异动类型（22 个，slug 与上游类型码的映射见 ADR 0030）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnusualKind {
    /// 火箭发射（8201）。
    Rocket,
    /// 快速反弹（8202）。
    Rebound,
    /// 大笔买入（8193）。
    BigBuy,
    /// 封涨停板（4）。
    SealUp,
    /// 打开跌停板（32）。
    OpenDown,
    /// 有大买盘（64）。
    BigBid,
    /// 竞价上涨（8207）。
    AuctionUp,
    /// 高开5日线（8209）。
    GapUp5d,
    /// 向上缺口（8211）。
    GapUp,
    /// 60日新高（8213）。
    High60d,
    /// 60日大幅上涨（8215）。
    Surge60d,
    /// 加速下跌（8204）。
    AccelerateDown,
    /// 高台跳水（8203）。
    Plunge,
    /// 大笔卖出（8194）。
    BigSell,
    /// 封跌停板（8）。
    SealDown,
    /// 打开涨停板（16）。
    OpenUp,
    /// 有大卖盘（128）。
    BigAsk,
    /// 竞价下跌（8208）。
    AuctionDown,
    /// 低开5日线（8210）。
    GapDown5d,
    /// 向下缺口（8212）。
    GapDown,
    /// 60日新低（8214）。
    Low60d,
    /// 60日大幅下跌（8216）。
    Slump60d,
}

impl UnusualKind {
    /// 全部 22 个类型（顺序即 ADR 表的顺序，也是"全部类型"请求的参数顺序）。
    pub const ALL: [Self; 22] = [
        Self::Rocket,
        Self::Rebound,
        Self::BigBuy,
        Self::SealUp,
        Self::OpenDown,
        Self::BigBid,
        Self::AuctionUp,
        Self::GapUp5d,
        Self::GapUp,
        Self::High60d,
        Self::Surge60d,
        Self::AccelerateDown,
        Self::Plunge,
        Self::BigSell,
        Self::SealDown,
        Self::OpenUp,
        Self::BigAsk,
        Self::AuctionDown,
        Self::GapDown5d,
        Self::GapDown,
        Self::Low60d,
        Self::Slump60d,
    ];

    /// 全部 22 个类型的切片。
    #[must_use]
    pub fn all() -> &'static [Self] {
        &Self::ALL
    }

    /// 对外的 slug（也是端点 `type` 参数的小写名）。
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Rocket => "rocket",
            Self::Rebound => "rebound",
            Self::BigBuy => "big_buy",
            Self::SealUp => "seal_up",
            Self::OpenDown => "open_down",
            Self::BigBid => "big_bid",
            Self::AuctionUp => "auction_up",
            Self::GapUp5d => "gap_up_5d",
            Self::GapUp => "gap_up",
            Self::High60d => "high_60d",
            Self::Surge60d => "surge_60d",
            Self::AccelerateDown => "accelerate_down",
            Self::Plunge => "plunge",
            Self::BigSell => "big_sell",
            Self::SealDown => "seal_down",
            Self::OpenUp => "open_up",
            Self::BigAsk => "big_ask",
            Self::AuctionDown => "auction_down",
            Self::GapDown5d => "gap_down_5d",
            Self::GapDown => "gap_down",
            Self::Low60d => "low_60d",
            Self::Slump60d => "slump_60d",
        }
    }

    /// 上游类型码。
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Rocket => 8201,
            Self::Rebound => 8202,
            Self::BigBuy => 8193,
            Self::SealUp => 4,
            Self::OpenDown => 32,
            Self::BigBid => 64,
            Self::AuctionUp => 8207,
            Self::GapUp5d => 8209,
            Self::GapUp => 8211,
            Self::High60d => 8213,
            Self::Surge60d => 8215,
            Self::AccelerateDown => 8204,
            Self::Plunge => 8203,
            Self::BigSell => 8194,
            Self::SealDown => 8,
            Self::OpenUp => 16,
            Self::BigAsk => 128,
            Self::AuctionDown => 8208,
            Self::GapDown5d => 8210,
            Self::GapDown => 8212,
            Self::Low60d => 8214,
            Self::Slump60d => 8216,
        }
    }

    /// 中文名（实测有效的上游标签，日志 / 前端 i18n 兜底用）。
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rocket => "火箭发射",
            Self::Rebound => "快速反弹",
            Self::BigBuy => "大笔买入",
            Self::SealUp => "封涨停板",
            Self::OpenDown => "打开跌停板",
            Self::BigBid => "有大买盘",
            Self::AuctionUp => "竞价上涨",
            Self::GapUp5d => "高开5日线",
            Self::GapUp => "向上缺口",
            Self::High60d => "60日新高",
            Self::Surge60d => "60日大幅上涨",
            Self::AccelerateDown => "加速下跌",
            Self::Plunge => "高台跳水",
            Self::BigSell => "大笔卖出",
            Self::SealDown => "封跌停板",
            Self::OpenUp => "打开涨停板",
            Self::BigAsk => "有大卖盘",
            Self::AuctionDown => "竞价下跌",
            Self::GapDown5d => "低开5日线",
            Self::GapDown => "向下缺口",
            Self::Low60d => "60日新低",
            Self::Slump60d => "60日大幅下跌",
        }
    }

    /// 解析 slug（大小写不敏感、去空白）；未知值返回 `None`（API 层转 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.slug().eq_ignore_ascii_case(raw))
    }

    /// 上游类型码 → 类型；未知类型码返回 `None`（行会被丢弃）。
    #[must_use]
    pub fn from_code(code: u32) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.code() == code)
    }
}

impl fmt::Display for UnusualKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

/// push2ex 客户端配置（测试改 TTL / 页大小 / 熔断参数）。
#[derive(Debug, Clone)]
pub struct Push2exConfig {
    /// 上游基地址（不带尾部 `/`）。
    pub base_url: String,
    /// 交易时段缓存 TTL。
    pub trading_ttl: Duration,
    /// 非交易时段缓存 TTL。
    pub off_hours_ttl: Duration,
    /// 缓存条数上限。
    pub cache_capacity: usize,
    /// 单源熔断参数。
    pub breaker: BreakerConfig,
    /// 池子单页大小（生产 1000；测试可调小以覆盖翻页）。
    pub page_size: usize,
    /// 池子最多翻页数。
    pub max_pages: usize,
    /// 请求"今天"无数据时最多向前回退的自然日数。
    pub max_fallback_days: i64,
}

impl Default for Push2exConfig {
    fn default() -> Self {
        Self {
            base_url: PUSH2EX_BASE_URL.to_owned(),
            trading_ttl: TRADING_TTL,
            off_hours_ttl: OFF_HOURS_TTL,
            cache_capacity: 256,
            breaker: BreakerConfig::default(),
            page_size: POOL_PAGE_SIZE,
            max_pages: MAX_POOL_PAGES,
            max_fallback_days: MAX_FALLBACK_DAYS,
        }
    }
}

/// 东方财富 push2ex 客户端。
///
/// 单源熔断 + TTL 缓存 + stale 降级都在这一层；上层（`MarketProvider` / API）
/// 只看到扁平响应体或 [`MarketError`]。
pub struct Push2exClient {
    transport: Arc<dyn HttpTransport>,
    config: Push2exConfig,
    cache: TtlCache,
    breaker: CircuitBreaker,
    clock: ClockFn,
}

impl fmt::Debug for Push2exClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Push2exClient")
            .field("config", &self.config)
            .field("breaker", &self.breaker)
            .finish_non_exhaustive()
    }
}

/// 一次池子取数的结果：可以换前一天重试（`NoData`）还是直接失败（`Fatal`）。
enum PoolAttempt {
    /// 上游明确说"没有这一天的数据"（`rc!=0` / `data:null`），换前一天重试。
    NoData { rc: Option<i64> },
    /// 传输 / 结构错误：换日期也没用，直接按分类返回。
    Fatal(MarketError),
}

impl Push2exClient {
    /// 生产构造：reqwest 传输（[`crate::transport::ReqwestTransport`] 由宿主注入时
    /// 直接复用同一连接池）。
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>, config: Push2exConfig) -> Self {
        let clock: ClockFn = Arc::new(|| Utc::now());
        Self::with_clock(transport, config, clock)
    }

    /// 注入时钟（测试用固定时刻，生产用 `Utc::now`）。
    #[must_use]
    pub fn with_clock(
        transport: Arc<dyn HttpTransport>,
        config: Push2exConfig,
        clock: ClockFn,
    ) -> Self {
        let cache_capacity = config.cache_capacity;
        let breaker = CircuitBreaker::new(QuoteSourceKind::Eastmoney, config.breaker);
        Self {
            transport,
            config,
            cache: TtlCache::new(cache_capacity),
            breaker,
            clock,
        }
    }

    /// 熔断器指标（`/market-data/status` 可观察；与报价链的东财源同构）。
    #[must_use]
    pub fn health(&self) -> SourceHealth {
        self.breaker.health()
    }

    /// 涨停 / 跌停 / 炸板池（[`LimitPoolKind::Previous`] 供内部昨日池复用）。
    ///
    /// 返回扁平响应体：`{as_of, stale, source, kind, date, requested_date, count,
    /// items}`。`date` 是上游 `qdate`（实际数据日），`requested_date` 是请求的
    /// "今天"。
    pub async fn limit_pool(&self, kind: LimitPoolKind) -> Result<Value, MarketError> {
        let requested = self.today();
        let key = format!(
            "push2ex:{}:{}:{}",
            kind.endpoint(),
            kind.as_str(),
            requested.format("%Y%m%d")
        );
        self.cached_flat(&key, move || async move {
            self.fetch_pool(kind, requested).await
        })
        .await
    }

    /// 昨日涨停池（含**今日**表现）：情绪指标用，不是对外端点。
    ///
    /// 形状同 [`Push2exClient::limit_pool`]，`kind` 固定 `"previous"`；`change_pct`
    /// 是今日涨跌幅、`boards` 是昨日连板数（上游 `ylbc`）。
    pub async fn yesterday_limit_up_pool(&self) -> Result<Value, MarketError> {
        self.limit_pool(LimitPoolKind::Previous).await
    }

    /// 盘口异动；`kinds` 为空 = 全部 22 个类型。
    ///
    /// 返回扁平响应体：`{as_of, stale, source, types, count, items}`；
    /// `items = {time, symbol, name, type, type_code, info}`，`info` 原样透传。
    /// `limit` 会 clamp 到 `1..=200`（查询参数的 400 校验在 API 层）。
    pub async fn unusual(&self, kinds: &[UnusualKind], limit: usize) -> Result<Value, MarketError> {
        let limit = limit.clamp(1, MAX_UNUSUAL_LIMIT);
        let mut effective: Vec<UnusualKind> = Vec::new();
        for kind in kinds {
            if !effective.contains(kind) {
                effective.push(*kind);
            }
        }
        if effective.is_empty() {
            effective.extend(UnusualKind::ALL);
        }
        let codes = effective
            .iter()
            .map(|kind| kind.code().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let key = format!(
            "push2ex:wzchanges:{}:{codes}:{limit}",
            self.today().format("%Y%m%d")
        );
        let fetch_kinds = effective.clone();
        let fetch_codes = codes.clone();
        self.cached_flat(&key, move || async move {
            self.fetch_unusual(&fetch_kinds, &fetch_codes, limit).await
        })
        .await
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    fn today(&self) -> NaiveDate {
        self.now().with_timezone(&CN_TZ).date_naive()
    }

    /// 缓存 TTL：交易时段 30s，其余 300s。
    fn ttl(&self) -> Duration {
        if in_trading_session(self.now()) {
            self.config.trading_ttl
        } else {
            self.config.off_hours_ttl
        }
    }

    /// 缓存壳：新鲜命中 → 回；熔断打开 → 过期条目 stale 降级或报错；成功写缓存；
    /// 失败 → 有过期条目 stale 降级，否则按分类返回。
    async fn cached_flat<F, Fut>(&self, key: &str, fetch: F) -> Result<Value, MarketError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, MarketError>>,
    {
        if let Some(hit) = self.cache.fresh(key) {
            return Ok(hit);
        }
        if self.breaker.admit() == Admission::Skip {
            if let Some(stale) = self.cache.expired(key) {
                tracing::warn!(key, "push2ex 熔断打开，返回过期缓存（stale）");
                return Ok(stale);
            }
            return Err(MarketError::upstream("push2ex 熔断打开，且没有过期缓存"));
        }
        let ttl = self.ttl();
        match fetch().await {
            Ok(body) => {
                self.breaker.record_success();
                self.cache.store(key.to_owned(), body.clone(), ttl);
                Ok(body)
            }
            Err(err) => {
                let (status, force_open) = breaker_signal(&err);
                self.breaker
                    .record_failure(status, &err.to_string(), force_open);
                match self.cache.expired(key) {
                    Some(stale) => {
                        tracing::warn!(key, error = %err, "push2ex 取数失败，返回过期缓存（stale）");
                        Ok(stale)
                    }
                    None => Err(err),
                }
            }
        }
    }

    /// 请求"今天"的池子：`rc!=0` / `data:null` 时按自然日向前回退（≤ 7 天）。
    async fn fetch_pool(
        &self,
        kind: LimitPoolKind,
        requested: NaiveDate,
    ) -> Result<Value, MarketError> {
        let mut last_rc: Option<i64> = None;
        let max_days = self.config.max_fallback_days.max(0);
        let days = (0..=max_days).map(|offset| requested - chrono::Duration::days(offset));
        for day in days {
            match self.fetch_pool_on(kind, day).await {
                Ok((rows, qdate)) => {
                    let as_of = as_of_for(qdate, self.now());
                    let items: Vec<Value> = rows.iter().filter_map(limit_pool_item).collect();
                    return Ok(limit_pool_body(kind, qdate, requested, as_of, &items));
                }
                Err(PoolAttempt::NoData { rc }) => {
                    last_rc = rc.or(last_rc);
                }
                Err(PoolAttempt::Fatal(err)) => return Err(err),
            }
        }
        Err(MarketError::upstream(format!(
            "push2ex {} 向前回退 {max_days} 天仍无数据（最后 rc={}）",
            kind.as_str(),
            last_rc.map_or_else(|| "未知".to_owned(), |rc| rc.to_string())
        )))
    }

    /// 取某一个自然日的池子（含翻页）。
    async fn fetch_pool_on(
        &self,
        kind: LimitPoolKind,
        day: NaiveDate,
    ) -> Result<(Vec<Value>, NaiveDate), PoolAttempt> {
        let first = self
            .request_json(&self.pool_url(kind, day, 0))
            .await
            .map_err(PoolAttempt::Fatal)?;
        let rc = first.get("rc").and_then(Value::as_i64).unwrap_or(0);
        if rc != 0 {
            return Err(PoolAttempt::NoData { rc: Some(rc) });
        }
        let Some(data) = first.get("data").filter(|value| !value.is_null()) else {
            return Err(PoolAttempt::NoData { rc: None });
        };
        let qdate = integer(data.get("qdate"))
            .and_then(compact_date)
            .ok_or_else(|| {
                PoolAttempt::Fatal(MarketError::Invalid {
                    message: "push2ex 池子响应缺少合法的 data.qdate".to_owned(),
                })
            })?;
        let Some(pool) = data.get("pool").and_then(Value::as_array) else {
            return Err(PoolAttempt::Fatal(MarketError::Invalid {
                message: "push2ex 池子响应缺少 data.pool 数组".to_owned(),
            }));
        };
        let Some(tc) = integer(data.get("tc")) else {
            return Err(PoolAttempt::Fatal(MarketError::Invalid {
                message: "push2ex 池子响应缺少 data.tc".to_owned(),
            }));
        };
        let mut rows = pool.clone();
        let pages = page_count(tc, self.config.page_size, self.config.max_pages);
        for page in 1..pages {
            let payload = self
                .request_json(&self.pool_url(kind, day, page))
                .await
                .map_err(PoolAttempt::Fatal)?;
            let rc = payload.get("rc").and_then(Value::as_i64).unwrap_or(0);
            if rc != 0 {
                return Err(PoolAttempt::Fatal(MarketError::Invalid {
                    message: format!(
                        "push2ex {} 第 {page} 页返回 rc={rc}，分页数据不完整",
                        kind.as_str()
                    ),
                }));
            }
            let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
                return Err(PoolAttempt::Fatal(MarketError::Invalid {
                    message: format!(
                        "push2ex {} 第 {page} 页 data=null，分页数据不完整",
                        kind.as_str()
                    ),
                }));
            };
            let Some(page_pool) = data.get("pool").and_then(Value::as_array) else {
                return Err(PoolAttempt::Fatal(MarketError::Invalid {
                    message: format!("push2ex {} 第 {page} 页缺少 data.pool 数组", kind.as_str()),
                }));
            };
            rows.extend(page_pool.iter().cloned());
        }
        Ok((rows, qdate))
    }

    /// 某一页的池子 URL（`date` 必填、`Pageindex` 从 0 起）。
    fn pool_url(&self, kind: LimitPoolKind, date: NaiveDate, page: usize) -> String {
        format!(
            "{}/{}?ut={PUSH2EX_UT}&dpt={POOL_DPT}&Pageindex={page}&pagesize={}&sort={}&date={}",
            self.config.base_url,
            kind.endpoint(),
            self.config.page_size.max(1),
            kind.sort(),
            date.format("%Y%m%d"),
        )
    }

    /// 盘口异动取数：上游按 `tm` 倒序，取一页即"最新 N 条"。
    async fn fetch_unusual(
        &self,
        kinds: &[UnusualKind],
        codes: &str,
        limit: usize,
    ) -> Result<Value, MarketError> {
        let now = self.now();
        let url = format!(
            "{}/getAllStockChanges?ut={PUSH2EX_UT}&dpt={UNUSUAL_DPT}&pageindex=0&pagesize={limit}&type={codes}",
            self.config.base_url
        );
        let payload = self.request_json(&url).await?;
        let rc = payload.get("rc").and_then(Value::as_i64).unwrap_or(0);
        if rc != 0 {
            return Err(MarketError::upstream(format!(
                "push2ex 盘口异动返回 rc={rc}"
            )));
        }
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::upstream("push2ex 盘口异动返回 data=null"));
        };
        let Some(rows) = data.get("allstock").and_then(Value::as_array) else {
            return Err(MarketError::Invalid {
                message: "push2ex 异动响应缺少 data.allstock 数组".to_owned(),
            });
        };
        let items: Vec<Value> = rows
            .iter()
            .filter_map(unusual_item)
            .filter(|(kind, _)| kinds.contains(kind))
            .map(|(_, item)| item)
            .take(limit)
            .collect();
        let types: Vec<&str> = kinds.iter().map(|kind| kind.slug()).collect();
        Ok(json!({
            "as_of": rfc3339_in(now, CN_TZ),
            "stale": false,
            "source": SOURCE,
            "types": types,
            "count": items.len(),
            "items": items,
        }))
    }

    /// 一次 GET + JSON 解析；HTTP 错误分类与东财其它接口一致。
    async fn request_json(&self, url: &str) -> Result<Value, MarketError> {
        let response = self.transport.get(url).await?;
        let status = response.status;
        if status == 429 {
            return Err(MarketError::RateLimited {
                retry_after_secs: response
                    .retry_after_secs
                    .unwrap_or(DEFAULT_RETRY_AFTER_SECS),
            });
        }
        if (400..500).contains(&status) {
            return Err(MarketError::Rejected { status });
        }
        if !(200..300).contains(&status) {
            return Err(MarketError::status(
                status,
                format!("push2ex 返回 {status}"),
            ));
        }
        serde_json::from_slice(&response.body).map_err(|err| MarketError::Invalid {
            message: format!("push2ex 返回的不是 JSON：{err}"),
        })
    }
}

/// 熔断信号：`(上游状态码, 是否立即打开)`。429 / 403 立即打开，其余按阈值。
const fn breaker_signal(error: &MarketError) -> (Option<u16>, bool) {
    match error {
        MarketError::RateLimited { .. } => (Some(429), true),
        MarketError::Rejected { status } => (Some(*status), matches!(*status, 403 | 429)),
        MarketError::Upstream { status, .. } => (*status, false),
        _ => (None, false),
    }
}

/// 交易时段（Asia/Shanghai 工作日 09:15–11:30 / 13:00–15:00，含端点）。
fn in_trading_session(now: DateTime<Utc>) -> bool {
    let local = now.with_timezone(&CN_TZ);
    if matches!(local.weekday(), Weekday::Sat | Weekday::Sun) {
        return false;
    }
    let seconds = local.hour() * 3600 + local.minute() * 60 + local.second();
    (SESSION_AM_START..=SESSION_AM_END).contains(&seconds)
        || (SESSION_PM_START..=SESSION_PM_END).contains(&seconds)
}

/// `as_of` 规则：`qdate` 当日 15:00+08:00；若 `qdate` 是今天且未到 15:00，用抓取
/// 时刻（进程时钟）。
fn as_of_for(qdate: NaiveDate, now: DateTime<Utc>) -> DateTime<Utc> {
    let local = now.with_timezone(&CN_TZ);
    if qdate == local.date_naive() && local.hour() < 15 {
        return now;
    }
    cn_close(qdate).unwrap_or(now)
}

/// `qdate` 当日 15:00（Asia/Shanghai）。
fn cn_close(date: NaiveDate) -> Option<DateTime<Utc>> {
    date.and_hms_opt(15, 0, 0)
        .and_then(|naive| CN_TZ.from_local_datetime(&naive).earliest())
        .map(|time| time.with_timezone(&Utc))
}

/// `tc` / 页大小 / 上限 → 实际要取多少页（至少 1 页）。
fn page_count(tc: i64, page_size: usize, max_pages: usize) -> usize {
    let total = usize::try_from(tc).unwrap_or(0);
    total.div_ceil(page_size.max(1)).clamp(1, max_pages.max(1))
}

/// `YYYYMMDD` 整数 → [NaiveDate]（上游 `qdate` / `date` 的写法）。
fn compact_date(raw: i64) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(&raw.to_string(), "%Y%m%d").ok()
}

/// 池子响应体（扁平，与端点响应体一致）。
fn limit_pool_body(
    kind: LimitPoolKind,
    qdate: NaiveDate,
    requested: NaiveDate,
    as_of: DateTime<Utc>,
    items: &[Value],
) -> Value {
    json!({
        "as_of": rfc3339_in(as_of, CN_TZ),
        "stale": false,
        "source": SOURCE,
        "kind": kind.as_str(),
        "date": qdate.format("%Y-%m-%d").to_string(),
        "requested_date": requested.format("%Y-%m-%d").to_string(),
        "count": items.len(),
        "items": items,
    })
}

/// 上游一行池子 → 对外 item。
///
/// 字段并集见 ADR 0030 §2.1：缺的字段是 `null`（不补 0）。映射对四种池子通用：
/// 连板数取 `lbc`（昨日池用 `ylbc`）、首次封板取 `fbt`（昨日池用 `yfbt`），
/// 其余字段按上游出现与否取舍。
fn limit_pool_item(row: &Value) -> Option<Value> {
    let code = row.get("c").and_then(Value::as_str)?.trim();
    if code.is_empty() {
        return None;
    }
    let market = integer(row.get("m"))
        .and_then(|raw| u32::try_from(raw).ok())
        .unwrap_or(0);
    let name = row.get("n").and_then(Value::as_str).unwrap_or_default();
    let boards = integer(row.get("lbc")).or_else(|| integer(row.get("ylbc")));
    let first_seal_time = hhmmss(row.get("fbt")).or_else(|| hhmmss(row.get("yfbt")));
    Some(json!({
        "symbol": symbol_for(market, code),
        "name": name.trim(),
        "market": market,
        "price": scaled_price(row.get("p")),
        "change_pct": rounded(row.get("zdp"), 4),
        "amount": rounded(row.get("amount"), 2),
        "turnover_rate": rounded(row.get("hs"), 3),
        "float_market_cap": rounded(row.get("ltsz"), 2),
        "total_market_cap": rounded(row.get("tshare"), 2),
        "boards": boards,
        "first_seal_time": first_seal_time,
        "last_seal_time": hhmmss(row.get("lbt")),
        "seal_amount": rounded(row.get("fund"), 2),
        "broken_times": integer(row.get("zbc")),
        "limit_price": scaled_price(row.get("ztp")),
        "amplitude": rounded(row.get("zf"), 3),
        "pe_ratio": rounded(row.get("pe"), 2),
        "industry": industry(row.get("hybk")),
        "limit_stat": limit_stat(row.get("zttj")),
    }))
}

/// 上游一行异动 → `(类型, 对外 item)`；未知类型码 / 缺代码的行丢弃。
fn unusual_item(row: &Value) -> Option<(UnusualKind, Value)> {
    let code = row.get("c").and_then(Value::as_str)?.trim();
    if code.is_empty() {
        return None;
    }
    let market = integer(row.get("m"))
        .and_then(|raw| u32::try_from(raw).ok())
        .unwrap_or(0);
    let type_code = integer(row.get("t")).and_then(|raw| u32::try_from(raw).ok())?;
    let kind = UnusualKind::from_code(type_code)?;
    let name = row.get("n").and_then(Value::as_str).unwrap_or_default();
    let item = json!({
        "time": hhmmss(row.get("tm")),
        "symbol": symbol_for(market, code),
        "name": name.trim(),
        "type": kind.slug(),
        "type_code": type_code,
        "info": row.get("i").and_then(Value::as_str),
    });
    Some((kind, item))
}

/// 上游可能用 `"-"` / 字符串表示缺失；解析不出来的按 `null`（不补 0）。
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 读整数（接受 JSON number 与数字字符串）。
fn integer(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|raw| raw as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 保留 `digits` 位小数的数值字段；非有限值按 `null`。
fn rounded(value: Option<&Value>, digits: u32) -> Option<f64> {
    number(value)
        .filter(|raw| raw.is_finite())
        .map(|raw| round_to(raw, digits))
}

/// 价格：上游放大 1000 倍，`/1000` 后保留 3 位。
fn scaled_price(value: Option<&Value>) -> Option<f64> {
    number(value)
        .filter(|raw| raw.is_finite())
        .map(|raw| round_to(raw / 1000.0, 3))
}

/// `HHMMSS` 整数 → `"HH:MM:SS"`；非法值返回 `None`。
fn hhmmss(value: Option<&Value>) -> Option<String> {
    let raw = integer(value)?;
    if !(0..=235_959).contains(&raw) {
        return None;
    }
    let hours = raw / 10_000;
    let minutes = (raw / 100) % 100;
    let seconds = raw % 100;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    Some(format!("{hours:02}:{minutes:02}:{seconds:02}"))
}

/// 行业名（空串按 `null`）。
fn industry(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `zttj = {days,ct}` → `limit_stat = {days,times}`；缺字段整块 `null`。
fn limit_stat(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let days = integer(value.get("days"));
    let times = integer(value.get("ct")).or_else(|| integer(value.get("times")));
    match (days, times) {
        (Some(days), Some(times)) => Some(json!({ "days": days, "times": times })),
        _ => None,
    }
}

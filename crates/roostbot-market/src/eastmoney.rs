//! 东方财富实现。
//!
//! 四个上游域名：
//!
//! | 用途 | 地址 |
//! |---|---|
//! | 快照 / 报价 | `https://push2.eastmoney.com/api/qt/stock/get` |
//! | K 线 / 分时 | `https://push2his.eastmoney.com/api/qt/stock/{kline,trends2}/get` |
//! | 资金流（日线） | `https://push2his.eastmoney.com/api/qt/stock/fflow/daykline/get` |
//! | 逐笔成交 | `https://pushguest.eastmoney.com/api/qt/stock/details/get` |
//! | 搜索 | `https://searchapi.eastmoney.com/api/suggest/get` |
//! | 美股 F10（资料 / 财务 / 评级） | `https://datacenter.eastmoney.com/securities/api/data/v1/get` |
//!
//! 缓存 / 降级 / 错误分类都在这一层收口（见 [`crate::cache`]），
//! 上层（API 路由、行情工具）只看到 `{data, as_of, stale, source}` 信封。
//!
//! 面板接口（`/stocks/{symbol}/overview`、`/analyst-data`）的数据源是东财的
//! 美股 F10 数据集，只覆盖 NASDAQ / NYSE / AMEX；其它市场在 provider 层就返回
//! [`MarketError::Unavailable`]，由 API 翻成 501（不拿空数组冒充"没有数据"）。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc, Weekday};
use chrono_tz::Tz;
use futures_util::StreamExt;
use futures_util::future::{BoxFuture, join_all};
use serde_json::{Map, Value, json};

use crate::cache::TtlCache;
use crate::clist;
use crate::combo_risk::{self, RiskSeries, SeriesPoint};
use crate::error::MarketError;
use crate::multisource::SourceHealth;
use crate::panels;
use crate::parse::{
    CN_TZ, US_TZ, aggregate_trends, currency_for_market, fund_flow_row, int_field,
    parse_detail_line, parse_kline_line, parse_trend_line, rfc3339_in, rfc3339_utc, snapshot_row,
    tz_for_market, volume_unit_for_market,
};
use crate::push2ex::{LimitPoolKind, Push2exClient, Push2exConfig, UnusualKind};
use crate::quote::QuoteBatch;
use crate::secid::{
    SecId, SecIdCache, builtin_secid, normalize_symbol, secid_from_numeric, secid_from_suffix,
};
use crate::transport::{HttpTransport, ReqwestTransport};
use crate::{
    BarsQuery, InstrumentKind, MarketProvider, RankField, RankOrder, SectorKind, SnapshotKind,
};

/// 快照 TTL（秒级报价）。
pub const SNAPSHOT_TTL: Duration = Duration::from_secs(5);
/// 市场状态 TTL。
pub const STATUS_TTL: Duration = Duration::from_secs(15);
/// 分时 TTL。
pub const INTRADAY_TTL: Duration = Duration::from_secs(30);
/// 日线 TTL。
pub const DAILY_TTL: Duration = Duration::from_secs(60);
/// 盘中 K 线 TTL。
pub const BARS_INTRADAY_TTL: Duration = Duration::from_secs(30);
/// 日线 K 线 TTL。
pub const BARS_DAILY_TTL: Duration = Duration::from_secs(60);
/// 搜索 TTL。
pub const SEARCH_TTL: Duration = Duration::from_secs(30);
/// 股票名称 TTL（名称几乎不变，但跟着快照走也能接受）。
pub const NAMES_TTL: Duration = Duration::from_secs(3600);
/// 429 没给 `Retry-After` 时的默认退避。
pub const DEFAULT_RETRY_AFTER_SECS: u64 = 10;
/// K 线默认根数。
pub const DEFAULT_BARS_LIMIT: u32 = 300;
/// K 线上限（防止一次拉爆）。
pub const MAX_BARS_LIMIT: u32 = 1500;
/// 日线默认天数。
pub const DEFAULT_DAILY_DAYS: u32 = 250;
/// 日线上限。
pub const MAX_DAILY_DAYS: u32 = 1000;
/// 公司概览 TTL：报价跟着日线走，财报 / 资料一天内不会变。
pub const OVERVIEW_TTL: Duration = Duration::from_secs(60);
/// 分析师评级 TTL。
pub const ANALYST_TTL: Duration = Duration::from_secs(300);
/// 财报日历 TTL（与代理层同一取值；当前没有数据源，见 [`MarketProvider::earnings_calendar`]）。
pub const EARNINGS_TTL: Duration = Duration::from_secs(300);
/// 逐笔成交 TTL：明细一直在动，但只要 10s 内的快照。
pub const DETAILS_TTL: Duration = Duration::from_secs(10);
/// 逐笔默认条数。
pub const DEFAULT_DETAILS_LIMIT: u32 = 20;
/// 逐笔上限：上游 `pz`（页大小）实测最大 100，150 起返回空数组。
pub const MAX_DETAILS_LIMIT: u32 = 100;
/// 逐笔 / 资金流的公开 `ut`（2026-11 本机 curl 实测可用）。
pub const GUEST_UT: &str = "bd1d9ddb04089700cf9c27f6f7426281";
/// A 股聚合端点的 TTL：全市场 clist 一次要翻几十页，45s 内共享同一份结果。
pub const ASHARE_TTL: Duration = Duration::from_secs(45);
/// 组合风险 TTL：日线一天最多变一次，5 分钟内共享同一份结果（#172）。
pub const COMBO_RISK_TTL: Duration = Duration::from_secs(300);
/// clist 单页大小：上游硬上限 100（`pz=6000` 也只回 100 行，2026-11 实测）。
pub const CLIST_PAGE_SIZE: usize = 100;
/// 全市场最多翻多少页（100 页 = 1 万只，A 股约 5600 只）。
pub const CLIST_MAX_PAGES: usize = 100;
/// 翻页并发：太大容易触发东财限流，太小冷缓存会超过 2s。
pub const CLIST_CONCURRENCY: usize = 6;
/// 放量榜的候选数：每个候选一次日线请求，限制住上游扇出。
pub const VOLUME_SURGE_CANDIDATES: usize = 30;
/// 放量榜多取的日线根数：`days` 之外再留 10 根算「连续放量」。
pub const VOLUME_SURGE_EXTRA_DAYS: u32 = 10;
/// 放量榜默认返回条数。
pub const DEFAULT_VOLUME_SURGE_LIMIT: usize = 20;
/// 放量榜上限。
pub const MAX_VOLUME_SURGE_LIMIT: usize = 50;
/// 排行默认 / 上限条数（上游单页上限 100）。
pub const DEFAULT_RANK_LIMIT: usize = 20;
/// 排行上限。
pub const MAX_RANK_LIMIT: usize = 100;
/// 板块默认 / 上限条数。
pub const DEFAULT_SECTOR_LIMIT: usize = 50;
/// 板块上限。
pub const MAX_SECTOR_LIMIT: usize = 100;
/// 资金流日线的字段：`f51` 日期，`f52`-`f56` 主力 / 小 / 中 / 大 / 超大单净额，
/// `f57`-`f61` 主力 / 小 / 中 / 大 / 超大单净占比。
const FUND_FLOW_FIELDS: &str = "f51,f52,f53,f54,f55,f56,f57,f58,f59,f60,f61";

/// 快照请求的字段。
///
/// `f43` 现价 / `f44` 高 / `f45` 低 / `f46` 开 / `f47` 量 / `f48` 额 /
/// `f57` 代码 / `f58` 名称 / `f59` 小数位 / `f60` 昨收 / `f86` 行情时间 /
/// `f107` 市场 / `f116` 总市值 / `f162` 市盈率 / `f167` 市净率 /
/// `f169` 涨跌额 / `f170` 涨跌幅。
///
/// 末尾的 `f531` 是**五档的组选择子**：2026-11 本机 curl 实测，只请求
/// `f11`-`f40`（买五档 / 卖五档）时 push2 返回空的 `data: {}`；带上 `f531`
/// 才会把盘口一并返回。它本身没有值，只是打开这一组字段（见
/// [`crate::parse::order_book`]）。
pub const SNAPSHOT_FIELDS: &str = "f43,f44,f45,f46,f47,f48,f50,f51,f52,f57,f58,f59,f60,f86,f107,f116,f117,f162,f167,f169,f170,f171,f531";

/// 概览报价的字段（比快照多 52 周区间、币种与美股静态市盈率）。
///
/// `f163` 是美股市盈率（静，×100；美股 `f162` 恒为 0）、`f172` 币种、
/// `f174` / `f175` 52 周最高 / 最低（按 `f59` 放大，与价格同一套换算）。
pub const OVERVIEW_FIELDS: &str =
    "f43,f44,f45,f46,f47,f48,f57,f58,f59,f60,f86,f116,f163,f167,f169,f170,f172,f174,f175";

/// 美股 F10：公司资料。
const PROFILE_REPORT: &str = "RPT_USF10_INFO_ORGPROFILE";
const PROFILE_COLUMNS: &str = "SECUCODE,SECURITY_CODE,ORG_CODE,ORG_NAME,ORG_EN_ABBR,BELONG_INDUSTRY,FOUND_DATE,CHAIRMAN,REG_PLACE,ADDRESS,EMP_NUM,ORG_TEL,ORG_WEB,COUNTRY,ORG_PROFILE";
/// 美股 F10：证券资料（交易所 / ISIN / 上市日）。
const SECURITY_REPORT: &str = "RPT_USF10_INFO_SECURITYINFO";
const SECURITY_COLUMNS: &str = "SECUCODE,SECURITY_CODE,SECURITY_TYPE,LISTING_DATE,ISIN_CODE,TRADE_MARKET,YEAR_SETTLE_DAY,PAR_VALUE,ISSUE_PRICE,ISSUE_NUM";
/// 美股 F10：主要财务指标（单季 / 累计 / 年报混排，按 `DATE_TYPE_CODE` 过滤）。
const INDICATOR_REPORT: &str = "RPT_USF10_FN_GMAININDICATOR";
const INDICATOR_COLUMNS: &str = "SECUCODE,SECURITY_CODE,SECURITY_NAME_ABBR,REPORT_DATE,REPORT_TYPE,DATE_TYPE_CODE,CURRENCY_ABBR,CURRENCY,OPERATE_INCOME,PARENT_HOLDER_NETPROFIT,GROSS_PROFIT,BASIC_EPS,DILUTED_EPS,GROSS_PROFIT_RATIO,NET_PROFIT_RATIO,ROE_AVG,ROA";
/// 美股 F10：现金流（一行一个科目，`STD_ITEM_CODE` 003999 / 005002）。
const CASHFLOW_REPORT: &str = "RPT_USSK_FN_CASHFLOW";
const CASHFLOW_COLUMNS: &str = "SECUCODE,SECURITY_CODE,REPORT_DATE,REPORT,REPORT_TYPE,STD_ITEM_CODE,ITEM_NAME,AMOUNT,CURRENCY_ABBR";
/// 美股 F10：机构评级（目标价 / 评级 / 发布日期）。
const RATING_REPORT: &str = "RPT_USF10_INFO_ORGRATING";
const RATING_COLUMNS: &str =
    "SECUCODE,SECURITY_CODE,SECURITY_NAME_ABBR,ORG_NAME,RATING_NAME,TARGET_PRICE,PUBLISH_DATE";
/// 概览的日线根数：一年 260 根，够算 1Y / YTD。
const OVERVIEW_KLINES: u32 = 260;
/// 财务指标页大小：混排下 40 行大约 3 年的单季报。
const INDICATOR_PAGE_SIZE: u32 = 40;
/// 现金流页大小：300 行约 8 个季度的全部科目。
const CASHFLOW_PAGE_SIZE: u32 = 300;
/// 机构评级页大小。
const RATING_PAGE_SIZE: u32 = 50;

/// 上游基地址与各接口 TTL。测试直接改这个结构体（例如 TTL 0 验证 stale）。
#[derive(Debug, Clone)]
pub struct EastmoneyConfig {
    /// 快照域名（不带尾部 `/`）。
    pub push_url: String,
    /// K 线 / 分时域名。
    pub push_his_url: String,
    /// 搜索域名。
    pub search_url: String,
    /// 逐笔成交域名（pushguest；带 `timil=1` 才会回已收盘当天的明细）。
    pub push_guest_url: String,
    /// 美股 F10 数据域名（不带尾部 `/`）。
    pub datacenter_url: String,
    /// 快照缓存 TTL。
    pub snapshot_ttl: Duration,
    /// 市场状态缓存 TTL。
    pub status_ttl: Duration,
    /// 分时缓存 TTL。
    pub intraday_ttl: Duration,
    /// 日线缓存 TTL。
    pub daily_ttl: Duration,
    /// 盘中 K 线缓存 TTL。
    pub bars_intraday_ttl: Duration,
    /// 日线 K 线缓存 TTL。
    pub bars_daily_ttl: Duration,
    /// 搜索缓存 TTL。
    pub search_ttl: Duration,
    /// 名称缓存 TTL。
    pub names_ttl: Duration,
    /// 公司概览缓存 TTL。
    pub overview_ttl: Duration,
    /// 分析师评级缓存 TTL。
    pub analyst_ttl: Duration,
    /// 财报日历缓存 TTL（保留给将来的真实日历；当前接口恒 501，不写缓存）。
    pub earnings_ttl: Duration,
    /// 逐笔成交缓存 TTL。
    pub details_ttl: Duration,
    /// A 股聚合（breadth / rank / sectors / volume-surge）缓存 TTL。
    pub ashare_ttl: Duration,
    /// 组合风险（combo-risk）缓存 TTL：5 分钟。
    pub combo_risk_ttl: Duration,
    /// secid 正缓存 TTL。
    pub secid_ttl: Duration,
    /// secid 负缓存 TTL（未知标的不要每次都打搜索）。
    pub secid_negative_ttl: Duration,
    /// 响应缓存条数上限。
    pub cache_capacity: usize,
}

impl Default for EastmoneyConfig {
    fn default() -> Self {
        Self {
            push_url: "https://push2.eastmoney.com".to_owned(),
            push_his_url: "https://push2his.eastmoney.com".to_owned(),
            search_url: "https://searchapi.eastmoney.com".to_owned(),
            push_guest_url: "https://pushguest.eastmoney.com".to_owned(),
            datacenter_url: "https://datacenter.eastmoney.com".to_owned(),
            snapshot_ttl: SNAPSHOT_TTL,
            status_ttl: STATUS_TTL,
            intraday_ttl: INTRADAY_TTL,
            daily_ttl: DAILY_TTL,
            bars_intraday_ttl: BARS_INTRADAY_TTL,
            bars_daily_ttl: BARS_DAILY_TTL,
            search_ttl: SEARCH_TTL,
            names_ttl: NAMES_TTL,
            overview_ttl: OVERVIEW_TTL,
            analyst_ttl: ANALYST_TTL,
            earnings_ttl: EARNINGS_TTL,
            details_ttl: DETAILS_TTL,
            ashare_ttl: ASHARE_TTL,
            combo_risk_ttl: COMBO_RISK_TTL,
            secid_ttl: Duration::from_secs(3600),
            secid_negative_ttl: Duration::from_secs(300),
            cache_capacity: 2048,
        }
    }
}

/// 本实例最近观察到的上游健康度（`/market-data/status` 用）。
#[derive(Debug, Clone, Default)]
pub struct ProviderHealth {
    /// 连续失败次数。
    pub consecutive_failures: u32,
    /// 最近一次上游 HTTP 状态（网络错误为 `None`）。
    pub last_status: Option<u16>,
    /// 最近一次失败的简述。
    pub last_error: Option<String>,
    /// 最近一次成功时间。
    pub last_success_at: Option<DateTime<Utc>>,
    /// 最近一次失败时间。
    pub last_failure_at: Option<DateTime<Utc>>,
    /// 多源链里每一源的熔断 / 指标快照（直接使用东财 provider 时为空）。
    pub sources: Vec<SourceHealth>,
}

impl ProviderHealth {
    /// `ok` / `degraded` / `down`，与代理层同一套阈值（连续 3 次失败 = down）。
    ///
    /// 多源链还会看每一源的熔断状态：只要有源打开（但整条链还能出数），
    /// 就报 `degraded`——"在用备源"是运维需要看见的事实。
    #[must_use]
    pub fn upstream(&self) -> &'static str {
        if self.consecutive_failures >= 3 {
            "down"
        } else if self.consecutive_failures > 0
            || self.sources.iter().any(|source| source.state != "closed")
        {
            "degraded"
        } else {
            "ok"
        }
    }
}

/// 快照行要不要多拉一块"资金流"。
///
/// 资金流是**另一个端点**（`fflow/daykline/get`），每个标的会多一次请求；批量
/// 快照 / 单标的快照要，`POST /stocks/names` 只要名称，不要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extras {
    None,
    FundFlow,
}

/// 东方财富原生行情数据源。
#[derive(Debug)]
pub struct EastmoneyProvider {
    transport: Arc<dyn HttpTransport>,
    config: EastmoneyConfig,
    cache: TtlCache,
    secids: SecIdCache,
    /// push2ex（池子 / 盘口异动）客户端：懒构造，复用同一个传输层与连接池。
    push2ex: OnceLock<Push2exClient>,
    health: Mutex<ProviderHealth>,
}

impl EastmoneyProvider {
    /// 生产构造：reqwest 直连；`ROOSTBOT_MARKET_NO_PROXY=1` 时忽略环境代理。
    ///
    /// 不返回 `Result`：client 构造失败会保留原因，真正请求时统一报
    /// [`MarketError::Upstream`]，构造本身不 panic。
    #[must_use]
    pub fn from_env() -> Self {
        Self::with_transport(
            Arc::new(ReqwestTransport::from_env()),
            EastmoneyConfig::default(),
        )
    }

    /// 注入传输层（测试用假实现；也允许宿主换 client）。
    #[must_use]
    pub fn with_transport(transport: Arc<dyn HttpTransport>, config: EastmoneyConfig) -> Self {
        Self {
            transport,
            cache: TtlCache::new(config.cache_capacity),
            secids: SecIdCache::new(config.secid_ttl, config.secid_negative_ttl),
            push2ex: OnceLock::new(),
            config,
            health: Mutex::new(ProviderHealth::default()),
        }
    }

    /// push2ex 客户端（懒构造）：只有池子 / 盘口异动端点会用到，复用同一个
    /// [`HttpTransport`]，测试注入的假传输因此能直接回放 push2ex fixture。
    fn push2ex(&self) -> &Push2exClient {
        self.push2ex.get_or_init(|| {
            Push2exClient::new(Arc::clone(&self.transport), Push2exConfig::default())
        })
    }

    /// 本实例观察到的上游健康度。
    #[must_use]
    pub fn health(&self) -> ProviderHealth {
        self.health
            .lock()
            .map_or_else(|_| ProviderHealth::default(), |health| health.clone())
    }

    fn record_success(&self, status: u16) {
        if let Ok(mut health) = self.health.lock() {
            health.consecutive_failures = 0;
            health.last_status = Some(status);
            health.last_error = None;
            health.last_success_at = Some(Utc::now());
        }
    }

    fn record_failure(&self, status: Option<u16>, error: &str) {
        if let Ok(mut health) = self.health.lock() {
            health.consecutive_failures = health.consecutive_failures.saturating_add(1);
            health.last_status = status;
            health.last_error = Some(error.to_owned());
            health.last_failure_at = Some(Utc::now());
        }
    }

    /// 一次 GET + JSON 解析，错误分类在这里收口。
    async fn fetch_json(&self, url: &str) -> Result<Value, MarketError> {
        let response = self.transport.get(url).await?;
        let status = response.status;
        if status == 429 {
            let retry_after_secs = response
                .retry_after_secs
                .unwrap_or(DEFAULT_RETRY_AFTER_SECS);
            self.record_failure(Some(status), "上游限流");
            return Err(MarketError::RateLimited { retry_after_secs });
        }
        if (400..500).contains(&status) {
            self.record_failure(Some(status), "上游拒绝请求");
            return Err(MarketError::Rejected { status });
        }
        if !(200..300).contains(&status) {
            self.record_failure(Some(status), "上游返回非 2xx");
            return Err(MarketError::status(
                status,
                format!("东方财富返回 {status}"),
            ));
        }
        match serde_json::from_slice::<Value>(&response.body) {
            Ok(value) => {
                self.record_success(status);
                Ok(value)
            }
            Err(err) => {
                self.record_failure(Some(status), "响应不是 JSON");
                Err(MarketError::Invalid {
                    message: format!("东方财富返回的不是 JSON：{err}"),
                })
            }
        }
    }

    /// symbol → secid：内置表 → 后缀 → 纯数字推断 → 搜索反查（结果缓存）。
    async fn resolve_secid(&self, kind: InstrumentKind, raw: &str) -> Result<SecId, MarketError> {
        let symbol = normalize_symbol(raw);
        if symbol.is_empty() {
            return Err(MarketError::NotFound {
                symbol: raw.to_owned(),
            });
        }
        let key = format!("{}:{symbol}", kind.as_str());
        if let Some(cached) = self.secids.get(&key) {
            return cached.ok_or_else(|| MarketError::NotFound {
                symbol: symbol.clone(),
            });
        }
        if let Some(secid) = builtin_secid(kind, &symbol)
            .or_else(|| secid_from_suffix(&symbol))
            .or_else(|| secid_from_numeric(kind, &symbol))
        {
            self.secids.insert(key, Some(secid.clone()));
            return Ok(secid);
        }
        let resolved = self.search_secid(&symbol).await?;
        self.secids.insert(key, resolved.clone());
        resolved.ok_or(MarketError::NotFound { symbol })
    }

    /// 搜索接口反查 secid；没有命中返回 `Ok(None)`（由调用方转成 NotFound）。
    async fn search_secid(&self, symbol: &str) -> Result<Option<SecId>, MarketError> {
        let url = format!(
            "{}/api/suggest/get?input={}&type=14&count=10",
            self.config.search_url,
            encode_query(symbol)
        );
        let payload = self.fetch_json(&url).await?;
        let Some(rows) = payload
            .pointer("/QuotationCodeTable/Data")
            .and_then(Value::as_array)
        else {
            return Ok(None);
        };
        let exact = rows.iter().find(|row| {
            row.get("Code")
                .and_then(Value::as_str)
                .is_some_and(|code| code.eq_ignore_ascii_case(symbol))
        });
        let Some(row) = exact.or_else(|| rows.first()) else {
            return Ok(None);
        };
        let Some(code) = row.get("Code").and_then(Value::as_str) else {
            return Ok(None);
        };
        let market = row
            .get("MktNum")
            .and_then(Value::as_str)
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .or_else(|| {
                row.get("QuoteID")
                    .and_then(Value::as_str)
                    .and_then(|id| id.split_once('.'))
                    .and_then(|(market, _)| market.parse::<u32>().ok())
            });
        let Some(market) = market else {
            return Ok(None);
        };
        Ok(Some(SecId {
            market,
            code: code.to_owned(),
        }))
    }

    fn snapshot_url(&self, secid: &SecId) -> String {
        format!(
            "{}/api/qt/stock/get?secid={}&fields={SNAPSHOT_FIELDS}",
            self.config.push_url,
            secid.as_id()
        )
    }

    /// 单个标的的快照行（没有 `snapshots` 包装）。
    ///
    /// `extras` 决定要不要顺带取资金流：它是另一个端点，失败**不影响**快照本身
    /// （整块省略，不填 0）。
    async fn fetch_snapshot_row(
        &self,
        kind: InstrumentKind,
        requested: &str,
        extras: Extras,
    ) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, requested).await?;
        let payload = self.fetch_json(&self.snapshot_url(&secid)).await?;
        if payload.get("rc").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Err(MarketError::NotFound {
                symbol: requested.to_owned(),
            });
        }
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::NotFound {
                symbol: requested.to_owned(),
            });
        };
        let mut row = snapshot_row(kind, requested, &secid, data);
        if extras == Extras::FundFlow
            && let Some(flow) = self.fund_flow(&secid).await
            && let Some(map) = row.as_object_mut()
        {
            map.insert("fund_flow".to_owned(), flow);
        }
        Ok(row)
    }

    /// 一次"可选"取数：失败只记 debug，不进健康度、不影响主响应。
    async fn fetch_json_optional(&self, url: &str) -> Option<Value> {
        match self.transport.get(url).await {
            Ok(response) if (200..300).contains(&response.status) => {
                serde_json::from_slice::<Value>(&response.body).ok()
            }
            Ok(response) => {
                tracing::debug!(
                    status = response.status,
                    url,
                    "可选行情数据不可用，省略该块"
                );
                None
            }
            Err(err) => {
                tracing::debug!(error = %err, url, "可选行情数据请求失败，省略该块");
                None
            }
        }
    }

    /// 个股资金流（最近一个交易日）。
    ///
    /// 端点：`push2his .../api/qt/stock/fflow/daykline/get`（2026-11 本机 curl
    /// 实测）。**只取 A 股**（market 0 / 1）：
    ///
    /// - A 股：`f52` = `f55+f56`（主力 = 大单 + 超大单）、四类净额闭合，
    ///   占比 = 净额 ÷ 成交额，口径自洽；
    /// - 美股 / 港股：端点也返回数字，但四类净额**不闭合**、占比与成交额也对不上，
    ///   口径无法核实——按"诚实"原则整块省略，不拿可疑数字冒充资金流；
    /// - 指数：没有个股口径的资金流，同样省略。
    async fn fund_flow(&self, secid: &SecId) -> Option<Value> {
        if !matches!(secid.market, 0 | 1) {
            return None;
        }
        let url = format!(
            "{}/api/qt/stock/fflow/daykline/get?lmt=1&klt=101&fields1=f1,f2,f3,f7&fields2={FUND_FLOW_FIELDS}&ut={GUEST_UT}&secid={}",
            self.config.push_his_url,
            secid.as_id()
        );
        let payload = self.fetch_json_optional(&url).await?;
        let line = payload
            .get("data")?
            .get("klines")?
            .as_array()?
            .last()?
            .as_str()?;
        fund_flow_row(line)
    }

    /// 逐笔成交 URL。`po=1` = 最新在前（我们自己在解析后按时间升序排）。
    fn details_url(&self, secid: &SecId, limit: u32) -> String {
        format!(
            "{}/api/qt/stock/details/get?timil=1&fields1=f1,f2,f3,f4&fields2=f51,f52,f53,f54,f55&fltt=2&ut={GUEST_UT}&pn=1&pz={limit}&po=1&secid={}",
            self.config.push_guest_url,
            secid.as_id()
        )
    }

    /// 逐笔的日期锚点：快照的 `f86`（行情时间，epoch 秒 → 毫秒）。
    ///
    /// 逐笔明细只有 `HH:MM:SS`，没有日期；周末 / 节假日锚点仍是**上一个交易日**，
    /// 所以不能拿"现在"当日期。
    async fn quote_time(&self, secid: &SecId, symbol: &str) -> Result<i64, MarketError> {
        let url = format!(
            "{}/api/qt/stock/get?secid={}&fields=f86,f107",
            self.config.push_url,
            secid.as_id()
        );
        let payload = self.fetch_json(&url).await?;
        let data = payload
            .get("data")
            .filter(|value| !value.is_null())
            .ok_or_else(|| MarketError::NotFound {
                symbol: symbol.to_owned(),
            })?;
        let seconds = int_field(data, "f86").ok_or_else(|| MarketError::Invalid {
            message: "东方财富快照缺 f86，逐笔没有日期锚点".to_owned(),
        })?;
        Ok(seconds.saturating_mul(1000))
    }

    async fn details_inner(
        &self,
        secid: &SecId,
        symbol: &str,
        limit: u32,
        tz: Tz,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let payload = self.fetch_json(&self.details_url(secid, limit)).await?;
        if payload.get("rc").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        }
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        };
        let anchor_ms = self.quote_time(secid, symbol).await?;
        let anchor = DateTime::<Utc>::from_timestamp_millis(anchor_ms).unwrap_or_else(Utc::now);
        let mut details: Vec<Value> = data
            .get("details")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|line| parse_detail_line(line, anchor, tz))
                    .collect()
            })
            .unwrap_or_default();
        // 上游是最新在前；对外按时间升序（图表 / 表格都按正序读）。
        details.sort_by_key(|row| row.get("time").and_then(Value::as_i64).unwrap_or(0));
        let as_of = details
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64))
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or(anchor);
        Ok((
            json!({
                "symbol": normalize_symbol(symbol),
                "as_of": rfc3339_in(as_of, tz),
                "count": details.len(),
                "volume_unit": volume_unit_for_market(secid.market),
                "details": details,
            }),
            as_of,
        ))
    }

    /// 缓存壳：新鲜命中 → 直接回；成功 → 写缓存；失败 → 有过期条目就降级。
    async fn cached<F, Fut>(
        &self,
        key: &str,
        ttl: Duration,
        tz: Tz,
        fetch: F,
    ) -> Result<Value, MarketError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(Value, DateTime<Utc>), MarketError>>,
    {
        if let Some(hit) = self.cache.fresh(key) {
            return Ok(hit);
        }
        match fetch().await {
            Ok((data, as_of)) => {
                let envelope = envelope(data, as_of, tz);
                self.cache.store(key.to_owned(), envelope.clone(), ttl);
                Ok(envelope)
            }
            Err(err) => match self.cache.expired(key) {
                Some(stale) => {
                    tracing::warn!(error = %err, key, "东方财富取数失败，返回 stale 缓存");
                    Ok(stale)
                }
                None => Err(err),
            },
        }
    }

    async fn snapshots_inner(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let instrument = kind.instrument();
        let results = join_all(
            symbols
                .iter()
                .map(|symbol| self.fetch_snapshot_row(instrument, symbol, Extras::FundFlow)),
        )
        .await;
        let mut rows = Vec::new();
        let mut missing = Vec::new();
        let mut first_error: Option<MarketError> = None;
        for result in results {
            match result {
                Ok(row) => rows.push(row),
                Err(MarketError::NotFound { symbol }) => missing.push(symbol),
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
        if rows.is_empty() {
            if let Some(err) = first_error {
                return Err(err);
            }
            return Err(MarketError::NotFound {
                symbol: if missing.is_empty() {
                    symbols.join(",")
                } else {
                    missing.join(",")
                },
            });
        }
        let as_of = rows
            .iter()
            .filter_map(|row| row.get("as_of").and_then(Value::as_i64))
            .max()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        Ok((
            json!({
                "as_of": rfc3339_utc(as_of),
                "snapshots": rows,
                "count": rows.len(),
            }),
            as_of,
        ))
    }

    /// 批量快照的**无缓存**版本：多源链自己负责缓存 / stale / 熔断。
    ///
    /// 为什么不复用 [`MarketProvider::snapshots`]：那个方法命中东财自己的 TTL
    /// 缓存（包括过期条目的 stale 降级），链就永远看不到"东财失败了"，也就
    /// 不会切到腾讯 / 新浪。
    pub(crate) async fn quotes_uncached(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<QuoteBatch, MarketError> {
        let instrument = kind.instrument();
        let tz = self.envelope_tz(instrument, symbols).await;
        let (data, as_of) = self.snapshots_inner(kind, symbols).await?;
        let rows = data
            .get("snapshots")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(QuoteBatch { rows, as_of, tz })
    }

    /// 信封 `as_of` 用哪个交易所时区：取第一个能解析标的的市场。
    async fn envelope_tz(&self, instrument: InstrumentKind, symbols: &[String]) -> Tz {
        for symbol in symbols {
            if let Ok(secid) = self.resolve_secid(instrument, symbol).await {
                return tz_for_market(secid.market);
            }
        }
        chrono_tz::UTC
    }

    async fn intraday_inner(
        &self,
        secid: &SecId,
        symbol: &str,
        minutes: u32,
        tz: Tz,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let url = format!(
            "{}/api/qt/stock/trends2/get?secid={}&fields1=f1,f2,f3,f4,f5,f6,f7,f8&fields2=f51,f52,f53,f54,f55,f56&iscr=0&ndays=1",
            self.config.push_his_url,
            secid.as_id()
        );
        let payload = self.fetch_json(&url).await?;
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        };
        let rows: Vec<Value> = data
            .get("trends")
            .and_then(Value::as_array)
            .map(|trends| {
                trends
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|line| parse_trend_line(line, tz))
                    .collect()
            })
            .unwrap_or_default();
        if rows.is_empty() {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        }
        let rows = aggregate_trends(&rows, minutes);
        let as_of = rows
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64))
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        let name = data.get("f58").and_then(Value::as_str);
        Ok((
            json!({
                "symbol": normalize_symbol(symbol),
                "name": name,
                "interval": interval_label(minutes),
                "timezone": tz.name(),
                "currency": currency_for_market(secid.market),
                "price_treatment": "raw",
                "count": rows.len(),
                "data": rows,
                "as_of": rfc3339_utc(as_of),
            }),
            as_of,
        ))
    }

    async fn daily_inner(
        &self,
        secid: &SecId,
        symbol: &str,
        days: u32,
        from: Option<&str>,
        to: Option<&str>,
        tz: Tz,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let url = format!(
            "{}/api/qt/stock/kline/get?secid={}&fields1=f1,f2,f3,f4,f5,f6&fields2=f51,f52,f53,f54,f55,f56,f57&klt=101&fqt=1&lmt={days}&end=20500101",
            self.config.push_his_url,
            secid.as_id()
        );
        let payload = self.fetch_json(&url).await?;
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        };
        let rows: Vec<Value> = data
            .get("klines")
            .and_then(Value::as_array)
            .map(|klines| {
                klines
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|line| parse_kline_line(line, tz))
                    .filter(|row| in_date_range(row, from, to))
                    .collect()
            })
            .unwrap_or_default();
        let as_of = rows
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64))
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        let name = data.get("f58").and_then(Value::as_str);
        let watermark = rows
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64));
        Ok((
            json!({
                "symbol": normalize_symbol(symbol),
                "name": name,
                "currency": currency_for_market(secid.market),
                "timezone": tz.name(),
                "price_treatment": "adjusted",
                "count": rows.len(),
                "data": rows,
                "as_of": rfc3339_utc(as_of),
                "cache": {
                    "watermark": watermark,
                    "complete": true,
                    "market_phase": market_phase(secid.market, Utc::now()),
                    "cached": false,
                },
            }),
            as_of,
        ))
    }

    // 参数是上游协议的直译（secid/instrument/query/…），拆结构体反而更难对照。
    #[allow(clippy::too_many_arguments)]
    async fn bars_inner(
        &self,
        secid: &SecId,
        instrument: &str,
        query: &BarsQuery,
        klt: u32,
        aggregate_minutes: u32,
        limit: u32,
        fetch_limit: u32,
        cache_key: &str,
        tz: Tz,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let url = format!(
            "{}/api/qt/stock/kline/get?secid={}&fields1=f1,f2,f3,f4,f5,f6&fields2=f51,f52,f53,f54,f55,f56&klt={klt}&fqt=1&lmt={fetch_limit}&end=20500101",
            self.config.push_his_url,
            secid.as_id()
        );
        let payload = self.fetch_json(&url).await?;
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::NotFound {
                symbol: instrument.to_owned(),
            });
        };
        let mut rows: Vec<Value> = data
            .get("klines")
            .and_then(Value::as_array)
            .map(|klines| {
                klines
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|line| parse_kline_line(line, tz))
                    .collect()
            })
            .unwrap_or_default();
        if aggregate_minutes > klt {
            rows = aggregate_trends(&rows, aggregate_minutes);
        }
        if let Some(after) = query.after {
            rows.retain(|row| {
                row.get("time")
                    .and_then(Value::as_i64)
                    .is_some_and(|time| time > after)
            });
        }
        if rows.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
            rows = rows.split_off(rows.len() - usize::try_from(limit).unwrap_or(0));
        }
        let as_of = rows
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64))
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        let watermark = rows
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64));
        let latest_date = rows
            .last()
            .and_then(|row| row.get("time_iso").and_then(Value::as_str))
            .and_then(|raw| raw.get(0..10));
        let decimals = int_field(data, "decimal").unwrap_or(2).clamp(0, 6);
        let phase = market_phase(secid.market, Utc::now());
        let records: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "time": row.get("time"),
                    "open": row.get("open"),
                    "high": row.get("high"),
                    "low": row.get("low"),
                    "close": row.get("close"),
                    "volume": row.get("volume"),
                    "is_final": true,
                    "time_iso": row.get("time_iso"),
                })
            })
            .collect();
        Ok((
            json!({
                "series": {
                    "header": {
                        "instrument_key": normalize_symbol(instrument),
                        "schema": query.schema,
                        "publisher": "eastmoney",
                        "price_treatment": "adjusted",
                        "price_currency": currency_for_market(secid.market),
                        "display_decimals": decimals,
                        "ts_unit": "ms",
                        "latest_trading_date": latest_date,
                        "watermark": watermark,
                        "market_phase": phase,
                    },
                    "records": records,
                },
                "page": { "next_cursor": Value::Null, "has_more": false },
                "cache": {
                    "cached": false,
                    "cache_key": cache_key,
                    "market_phase": phase,
                    "next_change_at": Value::Null,
                    "freshness": Value::Null,
                },
            }),
            as_of,
        ))
    }

    async fn search_inner(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let url = format!(
            "{}/api/suggest/get?input={}&type=14&count={limit}",
            self.config.search_url,
            encode_query(query)
        );
        let payload = self.fetch_json(&url).await?;
        let results: Vec<Value> = payload
            .pointer("/QuotationCodeTable/Data")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(search_row).collect())
            .unwrap_or_default();
        let now = Utc::now();
        Ok((
            json!({
                "query": query,
                "results": results,
                "count": results.len(),
                "as_of": rfc3339_utc(now),
            }),
            now,
        ))
    }

    async fn names_inner(&self, symbols: &[String]) -> Result<(Value, DateTime<Utc>), MarketError> {
        let results =
            join_all(symbols.iter().map(|symbol| {
                self.fetch_snapshot_row(InstrumentKind::Stock, symbol, Extras::None)
            }))
            .await;
        let mut names = BTreeMap::new();
        let mut as_of = Utc::now();
        for (symbol, result) in symbols.iter().zip(results) {
            if let Ok(row) = result {
                if let Some(name) = row.get("name").and_then(Value::as_str) {
                    names.insert(normalize_symbol(symbol), name.to_owned());
                }
                if let Some(time) = row
                    .get("as_of")
                    .and_then(Value::as_i64)
                    .and_then(DateTime::<Utc>::from_timestamp_millis)
                {
                    as_of = as_of.max(time);
                }
            }
        }
        Ok((
            json!({
                "names": names,
                "count": names.len(),
                "as_of": rfc3339_utc(as_of),
            }),
            as_of,
        ))
    }

    /// 带日期范围的日线（`/daily/*` 与行情工具共用）。
    ///
    /// 范围过滤在 provider 内做：东方财富的 `lmt` 是"最近 N 根"，不能直接当
    /// `from` 用，所以先按 `from` 估一个足够大的 N，再精确过滤。
    pub async fn daily_range(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, symbol).await?;
        let tz = tz_for_market(secid.market);
        let today = Utc::now().with_timezone(&tz).date_naive();
        let days = from
            .and_then(|raw| NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d").ok())
            .map_or(DEFAULT_DAILY_DAYS, |date| {
                u32::try_from((today - date).num_days().max(0))
                    .unwrap_or(MAX_DAILY_DAYS)
                    .saturating_add(2)
            })
            .clamp(1, MAX_DAILY_DAYS);
        let range = format!("{}-{}", from.unwrap_or(""), to.unwrap_or(""));
        let key = format!("native:daily:{}:{}:{}", secid.as_id(), days, range);
        let secid_owned = secid.clone();
        let symbol_owned = normalize_symbol(symbol);
        self.cached(&key, self.config.daily_ttl, tz, || async {
            self.daily_inner(&secid_owned, &symbol_owned, days, from, to, tz)
                .await
        })
        .await
    }

    /// 一批标的的名称（`POST /stocks/names` 用）。查不到的标的静默跳过。
    pub async fn names(&self, symbols: &[String]) -> Result<Value, MarketError> {
        let symbols: Vec<String> = symbols
            .iter()
            .map(|symbol| symbol.trim().to_owned())
            .filter(|symbol| !symbol.is_empty())
            .collect();
        if symbols.is_empty() {
            return Ok(envelope(
                json!({ "names": {}, "count": 0 }),
                Utc::now(),
                US_TZ,
            ));
        }
        let key = format!(
            "native:names:{}",
            symbols
                .iter()
                .map(|symbol| normalize_symbol(symbol))
                .collect::<Vec<_>>()
                .join(",")
        );
        self.cached(&key, self.config.names_ttl, US_TZ, || async {
            self.names_inner(&symbols).await
        })
        .await
    }

    // ---------------------------------------------------------------- 面板

    /// push2 报价 URL（快照与概览共用同一端点，字段不同）。
    fn quote_url(&self, secid: &SecId, fields: &str) -> String {
        format!(
            "{}/api/qt/stock/get?secid={}&fields={fields}",
            self.config.push_url,
            secid.as_id()
        )
    }

    /// datacenter 查询 URL。
    ///
    /// `filter` / `columns` 都做百分号编码：`(SECUCODE="GOOGL.O")` 里的引号、
    /// 括号、等号不编码会被个别中间层改写；东财接受编码后的形式（实测）。
    fn datacenter_url(
        &self,
        report: &str,
        columns: &str,
        filter: &str,
        page_size: u32,
        sort: Option<(&str, &str)>,
    ) -> String {
        let mut url = format!(
            "{}/securities/api/data/v1/get?reportName={report}&columns={}&filter={}&pageNumber=1&pageSize={page_size}&source=SECURITIES&client=PC",
            self.config.datacenter_url,
            encode_query(columns),
            encode_query(filter),
        );
        if let Some((column, order)) = sort {
            let _ = write!(
                url,
                "&sortColumns={}&sortTypes={order}",
                encode_query(column)
            );
        }
        url
    }

    async fn datacenter(
        &self,
        report: &str,
        columns: &str,
        filter: &str,
        page_size: u32,
        sort: Option<(&str, &str)>,
    ) -> Result<Value, MarketError> {
        let url = self.datacenter_url(report, columns, filter, page_size, sort);
        self.fetch_json(&url).await
    }

    /// 公司概览：报价（失败即整体失败）+ 美股 F10 资料 / 财务（缺失就省略）。
    async fn overview_inner(
        &self,
        secid: &SecId,
        symbol: &str,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let payload = self
            .fetch_json(&self.quote_url(secid, OVERVIEW_FIELDS))
            .await?;
        if payload.get("rc").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        }
        let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
            return Err(MarketError::NotFound {
                symbol: symbol.to_owned(),
            });
        };
        let market = int_field(data, "f107").map_or(secid.market, |value| {
            u32::try_from(value).unwrap_or(secid.market)
        });
        let tz = tz_for_market(market);
        let as_of = panels::quote_as_of(data).unwrap_or_else(Utc::now);

        let mut body = Map::new();
        body.insert("type".to_owned(), json!("company_overview"));
        body.insert("symbol".to_owned(), json!(symbol));
        if let Some(name) = data.get("f58").and_then(Value::as_str) {
            body.insert("name".to_owned(), json!(name));
            body.insert("nameLocal".to_owned(), json!(name));
        }
        body.insert(
            "currency".to_owned(),
            json!(panels::quote_currency(data, market)),
        );
        body.insert(
            "assetClass".to_owned(),
            json!(
                if market == 100 || infer_kind(symbol) == InstrumentKind::Index {
                    "index"
                } else {
                    "equity"
                }
            ),
        );
        body.insert("quote".to_owned(), panels::quote(data, market));

        if let Some(secucode) = panels::us_secucode(secid) {
            let filter = format!("(SECUCODE=\"{secucode}\")");
            let cashflow_filter = format!("(SECUCODE=\"{secucode}\")(REPORT_TYPE=\"单季报\")");
            let secid_id = secid.as_id();
            let futures: Vec<BoxFuture<'_, Result<Value, MarketError>>> = vec![
                Box::pin(self.datacenter(PROFILE_REPORT, PROFILE_COLUMNS, &filter, 1, None)),
                Box::pin(self.datacenter(SECURITY_REPORT, SECURITY_COLUMNS, &filter, 1, None)),
                Box::pin(self.datacenter(
                    INDICATOR_REPORT,
                    INDICATOR_COLUMNS,
                    &filter,
                    INDICATOR_PAGE_SIZE,
                    Some(("REPORT_DATE", "-1")),
                )),
                Box::pin(self.datacenter(
                    CASHFLOW_REPORT,
                    CASHFLOW_COLUMNS,
                    &cashflow_filter,
                    CASHFLOW_PAGE_SIZE,
                    Some(("REPORT_DATE", "-1")),
                )),
                Box::pin(self.daily_klines(&secid_id, OVERVIEW_KLINES)),
            ];
            let mut results = join_all(futures).await.into_iter();
            let profile = optional_block("company_profile", results.next());
            let security = optional_block("security_info", results.next());
            let indicators = optional_block("financial_indicators", results.next());
            let cashflow = optional_block("cash_flow", results.next());
            let klines = optional_block("quotations", results.next());

            let profile_row = first_row(profile.as_ref());
            let security_row = first_row(security.as_ref());
            let indicator_rows = rows_of(indicators.as_ref());
            let cashflow_rows = rows_of(cashflow.as_ref());
            let kline_rows = klines
                .as_ref()
                .map(|payload| kline_rows(payload, tz))
                .unwrap_or_default();

            if let Some(name_en) = profile_row
                .as_ref()
                .and_then(|row| row.get("ORG_EN_ABBR"))
                .and_then(Value::as_str)
            {
                body.insert("nameEn".to_owned(), json!(name_en));
            }
            if let Some(currency) = indicator_rows
                .first()
                .and_then(|row| row.get("CURRENCY_ABBR"))
                .and_then(Value::as_str)
            {
                body.insert("reportedCurrency".to_owned(), json!(currency));
            }
            let performance = panels::performance(&kline_rows);
            if !performance.is_null() {
                body.insert("performance".to_owned(), performance);
            }
            let quarters = panels::quarterly_fundamentals(&indicator_rows);
            if !quarters.is_empty() {
                body.insert("quarterlyFundamentals".to_owned(), json!(quarters));
            }
            let cash = panels::cash_flow(&cashflow_rows);
            if !cash.is_empty() {
                body.insert("cashFlow".to_owned(), json!(cash));
            }
            let profile = panels::company_profile(profile_row.as_ref(), security_row.as_ref());
            if !profile.is_null() {
                body.insert("profile".to_owned(), profile);
            }
        }
        Ok((Value::Object(body), as_of))
    }

    /// 分析师评级：只覆盖美股 F10（其它市场 501）。
    async fn analyst_inner(
        &self,
        secid: &SecId,
        symbol: &str,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let Some(secucode) = panels::us_secucode(secid) else {
            return Err(MarketError::Unavailable {
                code: "analyst_data_unavailable",
                message: format!(
                    "东方财富机构评级只覆盖美股（当前 secid {} 不是 105/106/107），没有 A 股 / 港股评级数据集",
                    secid.as_id()
                ),
            });
        };
        let filter = format!("(SECUCODE=\"{secucode}\")");
        let payload = self
            .datacenter(
                RATING_REPORT,
                RATING_COLUMNS,
                &filter,
                RATING_PAGE_SIZE,
                Some(("PUBLISH_DATE", "-1")),
            )
            .await?;
        let rows = panels::datacenter_rows(&payload)?;
        let now = Utc::now();
        let parsed = panels::analyst(&rows, now);
        let mut body = parsed.as_object().cloned().unwrap_or_default();
        body.insert("symbol".to_owned(), json!(normalize_symbol(symbol)));
        body.insert(
            "currency".to_owned(),
            json!(currency_for_market(secid.market)),
        );
        Ok((Value::Object(body), now))
    }

    /// 概览用的日线（`klt=101` / 前复权），只取 `lmt` 根。
    async fn daily_klines(&self, secid: &str, limit: u32) -> Result<Value, MarketError> {
        let url = format!(
            "{}/api/qt/stock/kline/get?secid={secid}&fields1=f1,f2,f3,f4,f5,f6&fields2=f51,f52,f53,f54,f55,f56,f57&klt=101&fqt=1&lmt={limit}&end=20500101",
            self.config.push_his_url
        );
        self.fetch_json(&url).await
    }

    // ------------------------------------------------------------ A 股聚合

    /// 一次 clist 单页请求（全市场 / 板块共用）。
    async fn clist_page(
        &self,
        fs: &str,
        fid: &str,
        order: RankOrder,
        page_size: usize,
        page: usize,
        fields: &str,
    ) -> Result<Value, MarketError> {
        let url = format!(
            "{}/api/qt/clist/get?pn={page}&pz={page_size}&po={}&np=1&ut={GUEST_UT}&fltt=2&invt=2&fid={fid}&fs={fs}&fields={fields}",
            self.config.push_url,
            order.po(),
        );
        self.fetch_json(&url).await
    }

    /// 全市场 A 股：第一页拿 `total`，其余页并发补齐（单页上限 100）。
    ///
    /// 任何一页失败都整单失败：缺页的分布是**错的**，不能拿"部分市场"
    /// 冒充全市场；由调用方的 stale 缓存兜底。
    async fn all_a_share_rows(&self) -> Result<Vec<clist::Row>, MarketError> {
        let first = self
            .clist_page(
                clist::ALL_A_SHARES_FS,
                "f3",
                RankOrder::Desc,
                CLIST_PAGE_SIZE,
                1,
                clist::QUOTE_FIELDS,
            )
            .await?;
        let mut rows = clist::rows(&first)?;
        // 没有 `total` 时，只有"第一页没取满"才能确定市场已取全；否则分页数
        // 未知，宁可报错也不要拿部分市场算分布。
        let pages = match clist::total(&first) {
            Some(total) => usize::try_from(total)
                .unwrap_or(usize::MAX)
                .div_ceil(CLIST_PAGE_SIZE)
                .clamp(1, CLIST_MAX_PAGES),
            None if rows.len() < CLIST_PAGE_SIZE => 1,
            None => {
                return Err(MarketError::Invalid {
                    message: "东方财富 clist 响应缺少 data.total，无法确认全市场分页".to_owned(),
                });
            }
        };
        if pages > 1 {
            let results = futures_util::stream::iter(2..=pages)
                .map(|page| async move {
                    self.clist_page(
                        clist::ALL_A_SHARES_FS,
                        "f3",
                        RankOrder::Desc,
                        CLIST_PAGE_SIZE,
                        page,
                        clist::QUOTE_FIELDS,
                    )
                    .await
                })
                .buffer_unordered(CLIST_CONCURRENCY)
                .collect::<Vec<Result<Value, MarketError>>>()
                .await;
            for result in results {
                rows.extend(clist::rows(&result?)?);
            }
        }
        rows.sort_by(|left, right| left.code.cmp(&right.code));
        rows.dedup_by(|left, right| left.code == right.code);
        Ok(rows)
    }

    /// `ashare_breadth` 的取数：全市场 clist → 涨跌分布。
    async fn ashare_breadth_inner(&self) -> Result<(Value, DateTime<Utc>), MarketError> {
        let rows = self.all_a_share_rows().await?;
        if rows.is_empty() {
            return Err(MarketError::Invalid {
                message: "东方财富 clist 未返回任何 A 股标的".to_owned(),
            });
        }
        let as_of = clist::latest_as_of(&rows).unwrap_or_else(Utc::now);
        let breadth = clist::breadth(&rows);
        let distribution: Vec<Value> = breadth
            .buckets
            .iter()
            .map(|bucket| json!({ "bucket": bucket.bucket, "count": bucket.count }))
            .collect();
        let body = json!({
            "total": breadth.total,
            "up": breadth.up,
            "down": breadth.down,
            "flat": breadth.flat,
            "limit_up": breadth.limit_up,
            "limit_down": breadth.limit_down,
            "temperature": breadth.temperature,
            "distribution": distribution,
        });
        Ok((body, as_of))
    }

    /// `ashare_rank` 的取数：单页全市场按 `fid` 排序。
    async fn ashare_rank_inner(
        &self,
        field: RankField,
        order: RankOrder,
        limit: usize,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let limit = limit.clamp(1, MAX_RANK_LIMIT);
        let payload = self
            .clist_page(
                clist::ALL_A_SHARES_FS,
                field.fid(),
                order,
                limit,
                1,
                clist::QUOTE_FIELDS,
            )
            .await?;
        let rows = clist::rows(&payload)?;
        let as_of = clist::latest_as_of(&rows).unwrap_or_else(Utc::now);
        let items: Vec<Value> = rows.iter().take(limit).map(clist::rank_item).collect();
        Ok((
            json!({
                "field": field.as_str(),
                "order": order.as_str(),
                "items": items,
            }),
            as_of,
        ))
    }

    /// `ashare_sectors` 的取数：板块列表（行业 / 概念），按涨跌幅降序。
    async fn ashare_sectors_inner(
        &self,
        kind: SectorKind,
        limit: usize,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let limit = limit.clamp(1, MAX_SECTOR_LIMIT);
        let payload = self
            .clist_page(
                kind.fs(),
                "f3",
                RankOrder::Desc,
                limit,
                1,
                clist::SECTOR_FIELDS,
            )
            .await?;
        let rows = clist::rows(&payload)?;
        let as_of = clist::latest_as_of(&rows).unwrap_or_else(Utc::now);
        let items: Vec<Value> = rows.iter().take(limit).map(clist::sector_item).collect();
        Ok((json!({ "kind": kind.as_str(), "items": items }), as_of))
    }

    /// `ashare_volume_surge` 的取数：量比前 N 的候选，逐只取日线算均量。
    ///
    /// 上游扇出上限是 [`VOLUME_SURGE_CANDIDATES`] 次日线请求（并发
    /// [`CLIST_CONCURRENCY`]），单只失败只丢那一只，不拖垮整张榜。
    async fn ashare_volume_surge_inner(
        &self,
        days: u32,
        limit: usize,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let candidates = self
            .clist_page(
                clist::ALL_A_SHARES_FS,
                "f10",
                RankOrder::Desc,
                VOLUME_SURGE_CANDIDATES,
                1,
                clist::QUOTE_FIELDS,
            )
            .await?;
        let rows = clist::rows(&candidates)?;
        let as_of = clist::latest_as_of(&rows).unwrap_or_else(Utc::now);
        let lookback = days.saturating_add(VOLUME_SURGE_EXTRA_DAYS);
        let results = futures_util::stream::iter(rows)
            .map(|row| async move {
                let daily = self
                    .daily(InstrumentKind::Stock, &row.symbol, lookback)
                    .await;
                (row, daily)
            })
            .buffer_unordered(CLIST_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut items = Vec::new();
        for (row, daily) in results {
            match daily {
                Ok(envelope) => {
                    if let Some(item) = surge_item(&row, &envelope, days) {
                        items.push(item);
                    }
                }
                Err(err) => {
                    tracing::debug!(symbol = %row.symbol, error = %err, "放量榜跳过该标的");
                }
            }
        }
        items.sort_by(|left, right| {
            let left = left.get("ratio").and_then(Value::as_f64).unwrap_or(0.0);
            let right = right.get("ratio").and_then(Value::as_f64).unwrap_or(0.0);
            right.total_cmp(&left)
        });
        items.truncate(limit.clamp(1, MAX_VOLUME_SURGE_LIMIT));
        Ok((json!({ "days": days, "items": items }), as_of))
    }

    /// `ashare_combo_risk` 的取数：逐只 + 基准取日线，对齐后交给
    /// [`combo_risk`] 计算。任意一只取数失败、或让本端的日线缓存降级为
    /// stale，都整单失败（由本端点的 stale 缓存兜底，没有就 502）：组合风险
    /// 不能把旧日线放进一个看起来新鲜的组合读数里。
    ///
    /// 基准是**追加在最后**的那一次请求：组合里恰好也有同代码的标的时，按
    /// 位置区分角色，不能按代码相等把组合成员误删。`as_of` 取对齐后的最后
    /// 一个交易日（`combo.as_of`），不是各序列原始末日的最大值。
    async fn ashare_combo_risk_inner(
        &self,
        symbols: &[String],
        weights: &[f64],
        days: u32,
        benchmark: &str,
    ) -> Result<(Value, DateTime<Utc>), MarketError> {
        let lookback = days.clamp(combo_risk::MIN_WINDOW, combo_risk::MAX_WINDOW);
        // 标的与基准共用同一次并发取数，顺序必须与 symbols 一致（权重按序对应）。
        let mut requested: Vec<(&str, InstrumentKind)> = symbols
            .iter()
            .map(|symbol| (symbol.as_str(), InstrumentKind::Stock))
            .collect();
        requested.push((benchmark, InstrumentKind::Index));
        let results = join_all(
            requested
                .iter()
                .map(|(symbol, kind)| async move { self.daily(*kind, symbol, lookback).await }),
        )
        .await;

        let benchmark_index = requested.len() - 1;
        let mut series = Vec::with_capacity(symbols.len());
        let mut benchmark_series = None;
        let mut date_times: Vec<(String, i64)> = Vec::new();
        for (index, ((symbol, _), body)) in requested.iter().zip(results).enumerate() {
            let body = body?;
            // 日线自己已经降级：旧数据能算，但算出来的组合读数会被读成"现在"。
            // 交给本端点缓存按 stale 回填或 502，不混算。
            if body.get("stale").and_then(Value::as_bool).unwrap_or(false) {
                return Err(MarketError::upstream(format!(
                    "{symbol} 的日线降级为 stale，组合风险不混算旧数据"
                )));
            }
            let (risk, times) = risk_series(symbol, &body)?;
            date_times.extend(times);
            // 最后追加的那次请求才是基准；同代码标的照常进组合。
            if index == benchmark_index {
                benchmark_series = Some(risk);
            } else {
                series.push(risk);
            }
        }
        let benchmark_series = benchmark_series.ok_or_else(|| MarketError::Invalid {
            message: format!("基准 {benchmark} 没有可用的日线"),
        })?;
        let combo = combo_risk::compute(&series, &benchmark_series, weights);
        if combo.aligned_days < combo_risk::MIN_HISTORY_DAYS {
            return Err(MarketError::InsufficientHistory {
                available: combo.aligned_days,
                minimum: combo_risk::MIN_HISTORY_DAYS,
            });
        }
        let body = combo.to_json(days, benchmark);
        // 对齐后的最后一天才是这份组合读数的时间：停牌 / 缺数据时它可能早于
        // 个别原始序列的末日，`as_of` 不能跟着原始序列走。
        let as_of = combo
            .as_of
            .as_deref()
            .and_then(|date| date_times.iter().find(|(day, _)| day == date))
            .and_then(|(_, time)| DateTime::<Utc>::from_timestamp_millis(*time))
            .unwrap_or_else(Utc::now);
        Ok((body, as_of))
    }
}

/// 面板里的可选块：失败只记一条 warn，然后省略——不拖垮整份概览。
fn optional_block(label: &str, result: Option<Result<Value, MarketError>>) -> Option<Value> {
    match result {
        Some(Ok(payload)) => Some(payload),
        Some(Err(err)) => {
            tracing::warn!(error = %err, block = label, "东方财富面板数据缺失，省略该块");
            None
        }
        None => None,
    }
}

fn rows_of(payload: Option<&Value>) -> Vec<Value> {
    payload
        .and_then(|payload| panels::datacenter_rows(payload).ok())
        .unwrap_or_default()
}

fn first_row(payload: Option<&Value>) -> Option<Value> {
    rows_of(payload).into_iter().next()
}

fn kline_rows(payload: &Value, tz: Tz) -> Vec<Value> {
    payload
        .get("data")
        .and_then(|data| data.get("klines"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .filter_map(|line| parse_kline_line(line, tz))
                .collect()
        })
        .unwrap_or_default()
}

/// 放量榜用的一根日线。
#[derive(Debug, Clone, Copy)]
struct DailyPoint {
    date: NaiveDate,
    volume: f64,
    amount: Option<f64>,
}

impl DailyPoint {
    fn from_row(row: &Value) -> Option<Self> {
        let date = row
            .get("time_iso")
            .and_then(Value::as_str)
            .and_then(|raw| raw.get(..10))
            .and_then(|raw| NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok())
            .or_else(|| {
                row.get("time")
                    .and_then(Value::as_i64)
                    .and_then(DateTime::<Utc>::from_timestamp_millis)
                    .map(|time| time.with_timezone(&CN_TZ).date_naive())
            })?;
        let volume = row.get("volume").and_then(Value::as_f64)?;
        Some(Self {
            date,
            volume,
            amount: row.get("amount").and_then(Value::as_f64),
        })
    }
}

/// 一只候选 → 放量榜的一行（`ratio` = 今日量 / 前 N 日均量）。
///
/// 今日这一根日线在盘中是**半根**，所以均量只用今天之前的完整交易日；
/// 今日量取快照（clist `f5`），拿不到才退回日线最后一根。数据不足
/// （没有历史、均量为 0）返回 `None`，不编一个 ratio。
fn surge_item(row: &clist::Row, envelope: &Value, days: u32) -> Option<Value> {
    let bars = envelope.get("data").and_then(Value::as_array)?;
    let mut history: Vec<DailyPoint> = bars.iter().filter_map(DailyPoint::from_row).collect();
    if history.is_empty() {
        return None;
    }
    let today = row
        .as_of
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
        .map(|time| time.with_timezone(&CN_TZ).date_naive());
    let last = history.last().copied();
    // 盘中 / 收盘后最后一根就是今天：今日量以快照为准，先从历史里拿掉。
    if let Some(today) = today {
        history.retain(|point| point.date != today);
    }
    let today_volume = row.volume.or_else(|| {
        last.filter(|point| Some(point.date) == today)
            .map(|point| point.volume)
    })?;
    let today_amount = row.amount.or_else(|| {
        last.filter(|point| Some(point.date) == today)
            .and_then(|point| point.amount)
    });
    if today_volume <= 0.0 {
        return None;
    }
    let window = usize::try_from(days).unwrap_or(usize::MAX).max(1);
    let recent: Vec<&DailyPoint> = history.iter().rev().take(window).collect();
    if recent.is_empty() {
        return None;
    }
    let divisor = f64::from(u32::try_from(recent.len()).unwrap_or(u32::MAX));
    let average_volume = recent.iter().map(|point| point.volume).sum::<f64>() / divisor;
    if average_volume <= 0.0 || !average_volume.is_finite() {
        return None;
    }
    let ratio = today_volume / average_volume;
    if !ratio.is_finite() {
        return None;
    }
    let average_amount = {
        let amounts: Vec<f64> = recent.iter().filter_map(|point| point.amount).collect();
        if amounts.len() == recent.len() && !amounts.is_empty() {
            let divisor = f64::from(u32::try_from(amounts.len()).unwrap_or(u32::MAX));
            Some(amounts.iter().sum::<f64>() / divisor)
        } else {
            None
        }
    };
    let amount_ratio = match (today_amount, average_amount) {
        (Some(amount), Some(average)) if average > 0.0 => Some(amount / average),
        _ => None,
    };
    // 连续放量：从今天往回数，量能高于"前 N 日均量"的连续交易日数。
    let mut streak = 0_u32;
    let mut series: Vec<f64> = history.iter().map(|point| point.volume).collect();
    series.push(today_volume);
    let mut index = series.len();
    while index > window {
        index -= 1;
        let divisor = f64::from(u32::try_from(window).unwrap_or(u32::MAX));
        let average = series[index - window..index].iter().sum::<f64>() / divisor;
        if average > 0.0 && series[index] > average {
            streak = streak.saturating_add(1);
        } else {
            break;
        }
    }
    let round = |value: f64| (value * 1000.0).round() / 1000.0;
    Some(json!({
        "symbol": row.symbol,
        "name": row.name,
        "price": row.price,
        "change_pct": row.change_pct,
        // `ratio` / `days` 是 #157 的形状；`volume_ratio` / `surge_days` /
        // `amount_ratio` 是 ADR 0019 的形状。
        "ratio": round(ratio),
        "volume_ratio": round(ratio),
        "amount": today_amount,
        "days": days,
        "surge_days": streak,
        "amount_ratio": amount_ratio.map(round),
    }))
}

#[async_trait]
impl MarketProvider for EastmoneyProvider {
    async fn market_status(&self) -> Result<Value, MarketError> {
        let now = Utc::now();
        self.cached(
            "native:status",
            self.config.status_ttl,
            US_TZ,
            || async move { Ok((status_data(now), now)) },
        )
        .await
    }

    async fn snapshots(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<Value, MarketError> {
        let symbols: Vec<String> = symbols
            .iter()
            .map(|symbol| symbol.trim().to_owned())
            .filter(|symbol| !symbol.is_empty())
            .collect();
        if symbols.is_empty() {
            return Err(MarketError::Invalid {
                message: "symbols 不能为空".to_owned(),
            });
        }
        // 信封时间取第一个能解析标的的交易所时区；行情页的批量请求通常是同一市场。
        let tz = self.envelope_tz(kind.instrument(), &symbols).await;
        let key = format!(
            "native:snapshots:{}:{}",
            kind.as_str(),
            symbols
                .iter()
                .map(|symbol| normalize_symbol(symbol))
                .collect::<Vec<_>>()
                .join(",")
        );
        self.cached(&key, self.config.snapshot_ttl, tz, || async {
            self.snapshots_inner(kind, &symbols).await
        })
        .await
    }

    async fn intraday(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        interval: &str,
    ) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, symbol).await?;
        let tz = tz_for_market(secid.market);
        let minutes = interval_minutes(interval);
        let key = format!("native:intraday:{}:{minutes}", secid.as_id());
        let secid_owned = secid;
        let symbol_owned = symbol.to_owned();
        self.cached(&key, self.config.intraday_ttl, tz, || async {
            self.intraday_inner(&secid_owned, &symbol_owned, minutes, tz)
                .await
        })
        .await
    }

    async fn daily(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        days: u32,
    ) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, symbol).await?;
        let tz = tz_for_market(secid.market);
        let days = days.clamp(1, MAX_DAILY_DAYS);
        let key = format!("native:daily:{}:{days}:", secid.as_id());
        let secid_owned = secid;
        let symbol_owned = normalize_symbol(symbol);
        self.cached(&key, self.config.daily_ttl, tz, || async {
            self.daily_inner(&secid_owned, &symbol_owned, days, None, None, tz)
                .await
        })
        .await
    }

    async fn bars(&self, instrument: &str, query: &BarsQuery) -> Result<Value, MarketError> {
        let kind = infer_kind(instrument);
        let secid = self.resolve_secid(kind, instrument).await?;
        let tz = tz_for_market(secid.market);
        let (klt, aggregate_minutes, ttl) = schema_params(&query.schema)?;
        let limit = query
            .limit
            .unwrap_or(DEFAULT_BARS_LIMIT)
            .clamp(1, MAX_BARS_LIMIT);
        let factor = if aggregate_minutes > klt {
            aggregate_minutes / klt
        } else {
            1
        };
        let fetch_limit = limit.saturating_mul(factor).min(MAX_BARS_LIMIT * 4);
        let key = format!(
            "native:bars:{}:{}:{}:{limit}",
            secid.as_id(),
            query.schema,
            query.after.unwrap_or(0)
        );
        let secid_owned = secid;
        let instrument_owned = instrument.to_owned();
        let query_owned = query.clone();
        self.cached(&key, ttl, tz, || async {
            self.bars_inner(
                &secid_owned,
                &instrument_owned,
                &query_owned,
                klt,
                aggregate_minutes,
                limit,
                fetch_limit,
                &key,
                tz,
            )
            .await
        })
        .await
    }

    async fn details(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        limit: u32,
    ) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, symbol).await?;
        let limit = limit.clamp(1, MAX_DETAILS_LIMIT);
        let tz = tz_for_market(secid.market);
        let key = format!("native:details:{}:{limit}", secid.as_id());
        let secid_owned = secid;
        let symbol_owned = normalize_symbol(symbol);
        self.cached(&key, self.config.details_ttl, tz, || async {
            self.details_inner(&secid_owned, &symbol_owned, limit, tz)
                .await
        })
        .await
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Value, MarketError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(envelope(
                json!({ "query": "", "results": [], "count": 0 }),
                Utc::now(),
                chrono_tz::UTC,
            ));
        }
        let limit = limit.clamp(1, 100);
        let key = format!("native:search:{}:{limit}", query.to_lowercase());
        let query_owned = query.to_owned();
        self.cached(&key, self.config.search_ttl, chrono_tz::UTC, || async {
            self.search_inner(&query_owned, limit).await
        })
        .await
    }

    async fn overview(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, symbol).await?;
        let tz = tz_for_market(secid.market);
        let key = format!("native:overview:{}", secid.as_id());
        let secid_owned = secid;
        let symbol_owned = normalize_symbol(symbol);
        self.cached(&key, self.config.overview_ttl, tz, || async {
            self.overview_inner(&secid_owned, &symbol_owned).await
        })
        .await
    }

    async fn analyst_data(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError> {
        let secid = self.resolve_secid(kind, symbol).await?;
        let tz = tz_for_market(secid.market);
        let key = format!("native:analyst:{}", secid.as_id());
        let secid_owned = secid;
        let symbol_owned = normalize_symbol(symbol);
        self.cached(&key, self.config.analyst_ttl, tz, || async {
            self.analyst_inner(&secid_owned, &symbol_owned).await
        })
        .await
    }

    async fn earnings_calendar(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        // 验证记录（2026-11，本机直连东财）：
        // - 美股：东财没有财报日历 / 一致预期 EPS 接口（`RPT_USF10_*` 里没有
        //   日历数据集，F10 页面也没有日历入口）；
        // - A 股：只有"预约披露时间表"（`RPT_PUBLIC_BS_APPOIN`），它是
        //   "哪一天披露定期报告"，没有 EPS 预期，也不能按美股 ticker 查。
        // 把它冒充成财报日历会让前端把披露日期当成财报事件，并把 A 股代码
        // 填进按 USD 显示 EPS 的卡片——所以这里如实报不可用。
        let _window = (from, to);
        Err(MarketError::Unavailable {
            code: "earnings_calendar_unavailable",
            message: "东方财富没有财报日历数据源（美股无日历接口；A 股只有定期报告预约披露表，不含 EPS 预期）"
                .to_owned(),
        })
    }

    async fn daily_range(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        // 同名 inherent 方法（带日期范围的日线），这里转给 trait 的调用方。
        EastmoneyProvider::daily_range(self, kind, symbol, from, to).await
    }

    async fn names(&self, symbols: &[String]) -> Result<Value, MarketError> {
        EastmoneyProvider::names(self, symbols).await
    }

    fn health(&self) -> ProviderHealth {
        EastmoneyProvider::health(self)
    }

    // ------------------------------------------------------------ A 股聚合

    async fn ashare_breadth(&self) -> Result<Value, MarketError> {
        self.cached(
            "native:ashare:breadth",
            self.config.ashare_ttl,
            chrono_tz::UTC,
            || async { self.ashare_breadth_inner().await },
        )
        .await
    }

    async fn ashare_rank(
        &self,
        field: RankField,
        order: RankOrder,
        limit: usize,
    ) -> Result<Value, MarketError> {
        let key = format!(
            "native:ashare:rank:{}:{}:{limit}",
            field.as_str(),
            order.as_str()
        );
        self.cached(&key, self.config.ashare_ttl, chrono_tz::UTC, || async {
            self.ashare_rank_inner(field, order, limit).await
        })
        .await
    }

    async fn ashare_sectors(&self, kind: SectorKind, limit: usize) -> Result<Value, MarketError> {
        let key = format!("native:ashare:sectors:{}:{limit}", kind.as_str());
        self.cached(&key, self.config.ashare_ttl, chrono_tz::UTC, || async {
            self.ashare_sectors_inner(kind, limit).await
        })
        .await
    }

    async fn ashare_volume_surge(&self, days: u32, limit: usize) -> Result<Value, MarketError> {
        let key = format!("native:ashare:volume-surge:{days}:{limit}");
        self.cached(&key, self.config.ashare_ttl, chrono_tz::UTC, || async {
            self.ashare_volume_surge_inner(days, limit).await
        })
        .await
    }

    // ------------------------------------------------------------ A 股 push2ex

    async fn ashare_limit_pools(&self, kind: LimitPoolKind) -> Result<Value, MarketError> {
        // `previous` 是情绪指标的内部值，外部端点传进来按参数非法处理（诚实报错）。
        if !kind.is_external() {
            return Err(MarketError::Invalid {
                message: format!(
                    "ashare_limit_pools 只接受 up/down/broken，收到 {}",
                    kind.as_str()
                ),
            });
        }
        self.push2ex().limit_pool(kind).await
    }

    async fn ashare_yesterday_limit_up_pool(&self) -> Result<Value, MarketError> {
        self.push2ex().yesterday_limit_up_pool().await
    }

    async fn ashare_unusual(
        &self,
        kinds: &[UnusualKind],
        limit: usize,
    ) -> Result<Value, MarketError> {
        self.push2ex().unusual(kinds, limit).await
    }
    async fn ashare_combo_risk(
        &self,
        symbols: &[String],
        weights: &[f64],
        days: u32,
        benchmark: &str,
    ) -> Result<Value, MarketError> {
        let weights_key: Vec<String> = weights
            .iter()
            .map(|weight| format!("{weight:.6}"))
            .collect();
        let key = format!(
            "native:ashare:combo-risk:{}:{}:{days}:{benchmark}",
            symbols.join(","),
            weights_key.join(",")
        );
        self.cached(&key, self.config.combo_risk_ttl, chrono_tz::UTC, || async {
            self.ashare_combo_risk_inner(symbols, weights, days, benchmark)
                .await
        })
        .await
    }
}

/// 日线信封 → 组合风险输入（日期 + 收盘价）与该序列的最新时间戳（Unix ms）。
fn risk_series(
    symbol: &str,
    body: &Value,
) -> Result<(RiskSeries, Vec<(String, i64)>), MarketError> {
    let rows = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| MarketError::Invalid {
            message: format!("{symbol} 的日线缺少 data 数组"),
        })?;
    let mut points = Vec::with_capacity(rows.len());
    let mut times = Vec::with_capacity(rows.len());
    for row in rows {
        let (Some(time), Some(date), Some(close)) = (
            row.get("time").and_then(Value::as_i64),
            row.get("time_iso")
                .and_then(Value::as_str)
                .and_then(|raw| raw.get(0..10)),
            row.get("close").and_then(Value::as_f64),
        ) else {
            continue;
        };
        points.push(SeriesPoint {
            date: date.to_owned(),
            close,
        });
        times.push((date.to_owned(), time));
    }
    let name = body.get("name").and_then(Value::as_str).map(str::to_owned);
    Ok((
        RiskSeries {
            symbol: symbol.to_owned(),
            name,
            points,
        },
        times,
    ))
}

/// 一次成功取数的统一信封。
///
/// **对象摊平到顶层**，数组才放进 `data`：前端（复用 dsalpha 的那套）
/// 读的是 `body.data`（K 线数组）/ `body.snapshots`（快照），不是 `body.data.data`。
fn envelope(data: Value, as_of: DateTime<Utc>, tz: Tz) -> Value {
    let mut body = match data {
        Value::Object(map) => map,
        other => {
            let mut map = serde_json::Map::new();
            map.insert("data".to_owned(), other);
            map
        }
    };
    body.insert("as_of".to_owned(), Value::String(rfc3339_in(as_of, tz)));
    body.insert("stale".to_owned(), Value::Bool(false));
    body.insert("source".to_owned(), Value::String("eastmoney".to_owned()));
    Value::Object(body)
}

fn search_row(row: &Value) -> Option<Value> {
    let code = row.get("Code").and_then(Value::as_str)?;
    let name = row.get("Name").and_then(Value::as_str);
    let exchange = row.get("JYS").and_then(Value::as_str);
    let market = row
        .get("MktNum")
        .and_then(Value::as_str)
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    let asset_class = match row.get("Classify").and_then(Value::as_str) {
        Some("Index" | "UsIndex" | "CnIndex") => "index",
        Some("Fund" | "UsFund") => "fund",
        _ => "equity",
    };
    Some(json!({
        "symbol": code,
        "name": name,
        "name_local": name,
        "name_en": Value::Null,
        "exchange": exchange,
        "exchangeShortName": exchange,
        "stockExchange": exchange,
        "secid": row.get("QuoteID"),
        "asset_class": asset_class,
        "currency": market.map_or("", currency_for_market),
        "type": row.get("SecurityTypeName"),
    }))
}

/// 日期范围过滤：`time_iso` 的前 10 位就是交易所日期。
fn in_date_range(row: &Value, from: Option<&str>, to: Option<&str>) -> bool {
    let Some(date) = row
        .get("time_iso")
        .and_then(Value::as_str)
        .and_then(|raw| raw.get(0..10))
    else {
        return false;
    };
    if let Some(from) = from.map(str::trim).filter(|value| !value.is_empty())
        && date < from
    {
        return false;
    }
    if let Some(to) = to.map(str::trim).filter(|value| !value.is_empty())
        && date > to
    {
        return false;
    }
    true
}

/// `interval` 字符串 → 分钟数。
fn interval_minutes(interval: &str) -> u32 {
    match interval.trim().to_ascii_lowercase().as_str() {
        "5min" | "5m" | "5" => 5,
        "15min" | "15m" | "15" => 15,
        "30min" | "30m" | "30" => 30,
        "1hour" | "1h" | "60min" | "60" => 60,
        "4hour" | "4h" | "240" => 240,
        _ => 1,
    }
}

/// 分钟数 → 回显给前端的 interval 名。
fn interval_label(minutes: u32) -> &'static str {
    match minutes {
        5 => "5min",
        15 => "15min",
        30 => "30min",
        60 => "1hour",
        240 => "4hour",
        _ => "1min",
    }
}

/// 协议 schema → (`klt`, 聚合分钟数, TTL)。
fn schema_params(schema: &str) -> Result<(u32, u32, Duration), MarketError> {
    match schema.trim() {
        "ohlcv-1m" => Ok((1, 1, BARS_INTRADAY_TTL)),
        "ohlcv-5m" => Ok((5, 5, BARS_INTRADAY_TTL)),
        "ohlcv-15m" => Ok((15, 15, BARS_INTRADAY_TTL)),
        "ohlcv-30m" => Ok((30, 30, BARS_INTRADAY_TTL)),
        "ohlcv-1h" => Ok((60, 60, BARS_INTRADAY_TTL)),
        "ohlcv-4h" => Ok((60, 240, BARS_INTRADAY_TTL)),
        "ohlcv-1d" => Ok((101, 101, BARS_DAILY_TTL)),
        other => Err(MarketError::Invalid {
            message: format!("不支持的 K 线 schema：{other:?}"),
        }),
    }
}

/// 从标的拼写推断它是不是指数（`/bars/{instrument}` 没有 kind 段）。
fn infer_kind(raw: &str) -> InstrumentKind {
    let symbol = normalize_symbol(raw);
    if matches!(
        symbol.as_str(),
        "SPX" | "GSPC" | "NDX" | "IXIC" | "DJIA" | "DJI" | "RUT" | "VIX"
    ) {
        return InstrumentKind::Index;
    }
    if let Some((stem, suffix)) = symbol.rsplit_once('.') {
        return match suffix {
            "SH" | "SS" => {
                if stem.starts_with("000") {
                    InstrumentKind::Index
                } else {
                    InstrumentKind::Stock
                }
            }
            "SZ" | "BJ" => {
                if stem.starts_with("399") || stem.starts_with("899") {
                    InstrumentKind::Index
                } else {
                    InstrumentKind::Stock
                }
            }
            _ => InstrumentKind::Stock,
        };
    }
    if symbol.chars().all(|ch| ch.is_ascii_digit())
        && (symbol.starts_with("399") || symbol.starts_with("899") || symbol.starts_with("000"))
    {
        return InstrumentKind::Index;
    }
    InstrumentKind::Stock
}

/// 市场状态：开市 / 盘前 / 盘后（美股），外加 A 股一段。
fn status_data(now: DateTime<Utc>) -> Value {
    let (open, early, after) = us_session(now);
    let us = if open { "open" } else { "closed" };
    json!({
        "market": us,
        "afterHours": after,
        "earlyHours": early,
        "serverTime": rfc3339_in(now, US_TZ),
        "timezone": US_TZ.name(),
        "providers": ["eastmoney"],
        "exchanges": { "nyse": us, "nasdaq": us },
        "cn": {
            "market": cn_session(now),
            "afterHours": false,
            "earlyHours": false,
            "serverTime": rfc3339_in(now, CN_TZ),
            "timezone": CN_TZ.name(),
        },
        "as_of": rfc3339_utc(now),
    })
}

fn us_session(now: DateTime<Utc>) -> (bool, bool, bool) {
    let local = now.with_timezone(&US_TZ);
    let weekday = !matches!(local.weekday(), Weekday::Sat | Weekday::Sun);
    let minutes = local.hour() * 60 + local.minute();
    (
        weekday && (570..960).contains(&minutes),
        weekday && (240..570).contains(&minutes),
        weekday && (960..1200).contains(&minutes),
    )
}

fn cn_session(now: DateTime<Utc>) -> &'static str {
    let local = now.with_timezone(&CN_TZ);
    let weekday = !matches!(local.weekday(), Weekday::Sat | Weekday::Sun);
    let minutes = local.hour() * 60 + local.minute();
    let open = weekday && ((570..690).contains(&minutes) || (780..900).contains(&minutes));
    if open { "open" } else { "closed" }
}

/// 当前市场阶段（只区分 open / closed；K 线头部与 cache 块共用）。
fn market_phase(market: u32, now: DateTime<Utc>) -> &'static str {
    match market {
        0 | 1 => {
            if cn_session(now) == "open" {
                "open"
            } else {
                "closed"
            }
        }
        _ => {
            if us_session(now).0 {
                "open"
            } else {
                "closed"
            }
        }
    }
}

/// query 值的最小百分号编码（搜索输入可能是中文）。
fn encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_and_schema_mapping() {
        assert_eq!(interval_minutes("1min"), 1);
        assert_eq!(interval_minutes("4hour"), 240);
        assert_eq!(interval_label(60), "1hour");
        assert_eq!(schema_params("ohlcv-1d").expect("已知 schema").0, 101);
        assert!(schema_params("ohlcv-1s").is_err());
    }

    #[test]
    fn infer_kind_handles_us_and_cn() {
        assert_eq!(infer_kind("^GSPC"), InstrumentKind::Index);
        assert_eq!(infer_kind("000300.SH"), InstrumentKind::Index);
        assert_eq!(infer_kind("600519.SH"), InstrumentKind::Stock);
        assert_eq!(infer_kind("000001.SZ"), InstrumentKind::Stock);
        assert_eq!(infer_kind("AAPL"), InstrumentKind::Stock);
    }

    // ------------------------------------------------------------ A 股聚合
    //
    // 这些测试用注入的假 HTTP 传输回放 clist / kline 的录制响应：一次网络都
    // 不打，覆盖翻页、分桶、排序参数、缓存命中与 stale 降级。

    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use chrono::TimeZone;

    use crate::transport::HttpResponse;

    /// 按 URL 子串回放响应；`failing` 打开后所有请求返回 503（模拟上游宕机）。
    #[derive(Debug)]
    struct ScriptedTransport {
        routes: Vec<(String, String)>,
        failing: AtomicBool,
        calls: AtomicUsize,
        urls: StdMutex<Vec<String>>,
    }

    impl ScriptedTransport {
        fn new(routes: Vec<(&str, Value)>) -> Self {
            Self {
                routes: routes
                    .into_iter()
                    .map(|(needle, body)| (needle.to_owned(), body.to_string()))
                    .collect(),
                failing: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
                urls: StdMutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn fail(&self) {
            self.failing.store(true, Ordering::SeqCst);
        }

        fn urls(&self) -> Vec<String> {
            self.urls
                .lock()
                .map(|urls| urls.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl HttpTransport for ScriptedTransport {
        async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut urls) = self.urls.lock() {
                urls.push(url.to_owned());
            }
            if self.failing.load(Ordering::SeqCst) {
                return Ok(HttpResponse {
                    status: 503,
                    body: b"{\"rc\":0,\"data\":null}".to_vec(),
                    retry_after_secs: None,
                });
            }
            for (needle, body) in &self.routes {
                if url.contains(needle.as_str()) {
                    return Ok(HttpResponse {
                        status: 200,
                        body: body.as_bytes().to_vec(),
                        retry_after_secs: None,
                    });
                }
            }
            Ok(HttpResponse {
                status: 404,
                body: b"{}".to_vec(),
                retry_after_secs: None,
            })
        }
    }

    fn ashare_provider(
        routes: Vec<(&str, Value)>,
        ashare_ttl: Duration,
    ) -> (EastmoneyProvider, Arc<ScriptedTransport>) {
        let transport = Arc::new(ScriptedTransport::new(routes));
        let config = EastmoneyConfig {
            ashare_ttl,
            ..EastmoneyConfig::default()
        };
        (
            EastmoneyProvider::with_transport(transport.clone(), config),
            transport,
        )
    }

    fn quote(code: &str, market: u32, change: f64) -> Value {
        json!({
            "f2": 10.0, "f3": change, "f5": 1000.0, "f6": 10_000.0,
            "f7": 2.0, "f8": 1.5, "f10": 1.2, "f12": code, "f13": market,
            "f14": "测试", "f124": 1_795_765_197_i64,
        })
    }

    #[tokio::test]
    async fn breadth_pages_the_whole_market_and_reuses_the_cache() {
        let (provider, transport) = ashare_provider(
            vec![
                (
                    "pn=1&pz=100",
                    clist::page(&[quote("600519", 1, 10.01), quote("300750", 0, 2.0)], 150),
                ),
                ("pn=2&pz=100", clist::page(&[quote("000001", 0, -1.0)], 150)),
            ],
            ASHARE_TTL,
        );

        let body = provider.ashare_breadth().await.expect("涨跌分布");
        assert_eq!(body["up"], 2);
        assert_eq!(body["down"], 1);
        assert_eq!(body["limit_up"], 1);
        assert_eq!(body["distribution"].as_array().map(Vec::len), Some(13));
        assert_eq!(body["stale"], false);
        assert_eq!(body["source"], "eastmoney");
        assert!(body["as_of"].as_str().is_some(), "信封必须带数据时间");
        assert_eq!(transport.calls(), 2, "150 只 = 2 页");

        // 45s 内再读一次：命中缓存，不能再打上游。
        let cached = provider.ashare_breadth().await.expect("缓存命中");
        assert_eq!(cached["source"], "cache");
        assert_eq!(transport.calls(), 2);
    }

    #[tokio::test]
    async fn a_failed_upstream_serves_the_expired_snapshot_as_stale() {
        let (provider, transport) = ashare_provider(
            vec![("clist/get", clist::page(&[quote("600519", 1, 5.0)], 1))],
            Duration::ZERO,
        );
        let fresh = provider.ashare_breadth().await.expect("首次成功");
        assert_eq!(fresh["stale"], false);
        let as_of = fresh["as_of"].as_str().map(str::to_owned);

        transport.fail();
        let stale = provider.ashare_breadth().await.expect("降级为 stale");
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["source"], "stale_cache");
        assert_eq!(stale["up"], 1, "旧数据的分布必须原样保留");
        assert_eq!(stale["as_of"].as_str().map(str::to_owned), as_of);
    }

    #[tokio::test]
    async fn rank_sends_the_field_direction_and_limit_upstream() {
        let (provider, transport) = ashare_provider(
            vec![(
                "fid=f10",
                clist::page(&[quote("600519", 1, 1.0), quote("300750", 0, 9.0)], 2),
            )],
            ASHARE_TTL,
        );

        let body = provider
            .ashare_rank(RankField::VolumeRatio, RankOrder::Asc, 5)
            .await
            .expect("量比榜");
        assert_eq!(body["field"], "volume_ratio");
        assert_eq!(body["order"], "asc");
        assert_eq!(body["items"].as_array().map(Vec::len), Some(2));
        assert_eq!(body["items"][0]["symbol"], "600519.SH");
        assert_eq!(body["items"][0]["turnover"], 1.5);

        let urls = transport.urls();
        let url = urls.first().expect("有请求");
        assert!(url.contains("fid=f10"), "量比榜按 f10 排序：{url}");
        assert!(url.contains("po=0"), "asc 对应 po=0：{url}");
        assert!(url.contains("pz=5"), "只取请求的条数：{url}");
        assert!(url.contains("fs=m:0+t:6"), "全市场 A 股：{url}");
    }

    #[tokio::test]
    async fn sectors_use_the_concept_filter_and_keep_the_leading_stock() {
        let (provider, transport) = ashare_provider(
            vec![(
                "fs=m:90+t:3",
                clist::page(
                    &[json!({
                        "f2": 1234.5, "f3": 3.2, "f6": 1.0e9, "f8": 2.1,
                        "f12": "BK0999", "f14": "概念板块", "f104": 12, "f105": 3,
                        "f124": 1_795_765_197_i64, "f128": "领涨股", "f140": "600519",
                        "f141": 1,
                    })],
                    1,
                ),
            )],
            ASHARE_TTL,
        );

        let body = provider
            .ashare_sectors(SectorKind::Concept, 20)
            .await
            .expect("概念板块");
        assert_eq!(body["kind"], "concept");
        assert_eq!(body["items"][0]["name"], "概念板块");
        assert_eq!(body["items"][0]["leading"], "领涨股");
        assert_eq!(body["items"][0]["up"], 12);
        assert!(transport.urls()[0].contains("fs=m:90+t:3"));
    }

    #[tokio::test]
    async fn volume_surge_divides_todays_volume_by_the_trailing_average() {
        let today = Utc.with_ymd_and_hms(2026, 11, 28, 7, 0, 0).unwrap();
        let mut candidate = quote("600519", 1, 2.0);
        candidate["f5"] = json!(3000.0);
        candidate["f124"] = json!(today.timestamp());
        let klines: Vec<String> = [
            "2026-11-21,10.00,10.00,10.00,10.00,1000,10000",
            "2026-11-24,10.00,10.00,10.00,10.00,1000,10000",
            "2026-11-25,10.00,10.00,10.00,10.00,1000,10000",
            "2026-11-26,10.00,10.00,10.00,10.00,1000,10000",
            "2026-11-27,10.00,10.00,10.00,10.00,1000,10000",
        ]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
        let (provider, transport) = ashare_provider(
            vec![
                ("clist/get", clist::page(&[candidate], 1)),
                (
                    "kline/get",
                    json!({ "rc": 0, "data": { "code": "600519", "klines": klines } }),
                ),
            ],
            ASHARE_TTL,
        );

        let body = provider.ashare_volume_surge(5, 10).await.expect("放量榜");
        assert_eq!(body["days"], 5);
        let item = &body["items"][0];
        assert_eq!(item["symbol"], "600519.SH");
        assert_eq!(item["ratio"], 3.0, "3000 手 / 前 5 日均量 1000 手");
        assert_eq!(item["days"], 5);
        assert!(
            transport.urls().iter().any(|url| url.contains("kline/get")),
            "放量榜必须取日线算均量"
        );
    }

    #[tokio::test]
    async fn an_empty_upstream_is_an_invalid_response_not_a_zero_breadth() {
        let (provider, _transport) = ashare_provider(
            vec![("clist/get", json!({ "rc": 0, "data": null }))],
            ASHARE_TTL,
        );
        let error = provider.ashare_breadth().await.expect_err("空市场要报错");
        assert!(matches!(error, MarketError::Invalid { .. }));
    }
}

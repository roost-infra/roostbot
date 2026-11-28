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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc, Weekday};
use chrono_tz::Tz;
use futures_util::future::{BoxFuture, join_all};
use serde_json::{Map, Value, json};

use crate::cache::TtlCache;
use crate::error::MarketError;
use crate::multisource::SourceHealth;
use crate::panels;
use crate::parse::{
    CN_TZ, US_TZ, aggregate_trends, currency_for_market, fund_flow_row, int_field,
    parse_detail_line, parse_kline_line, parse_trend_line, rfc3339_in, rfc3339_utc, snapshot_row,
    tz_for_market, volume_unit_for_market,
};
use crate::quote::QuoteBatch;
use crate::secid::{
    SecId, SecIdCache, builtin_secid, normalize_symbol, secid_from_numeric, secid_from_suffix,
};
use crate::transport::{HttpTransport, ReqwestTransport};
use crate::{BarsQuery, InstrumentKind, MarketProvider, SnapshotKind};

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
            config,
            health: Mutex::new(ProviderHealth::default()),
        }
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
            "{}/api/qt/stock/kline/get?secid={}&fields1=f1,f2,f3,f4,f5,f6&fields2=f51,f52,f53,f54,f55,f56&klt=101&fqt=1&lmt={days}&end=20500101",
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
            "{}/api/qt/stock/kline/get?secid={secid}&fields1=f1,f2,f3,f4,f5,f6&fields2=f51,f52,f53,f54,f55,f56&klt=101&fqt=1&lmt={limit}&end=20500101",
            self.config.push_his_url
        );
        self.fetch_json(&url).await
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
}

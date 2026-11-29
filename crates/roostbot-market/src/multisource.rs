//! 多源行情链 + 熔断降级。
//!
//! ## 为什么
//!
//! 东财字段最全，但**无 key、高频会被 429 / 封禁**。它是行情面板的单点：
//! 一旦被限流，`/snapshots/*`、`/intraday/*`、`/daily/*` 全部空白。这里给
//! **报价**能力配一条源链（默认 `eastmoney → tencent → sina`），任一源成功
//! 即返回，响应里的 `source` 写实际来源，便于面板与 `/market-data/status`
//! 观察降级发生在哪一层。
//!
//! 其余能力（分时 / 日线 / K 线 / 搜索 / 面板 F10）仍由东财提供：腾讯、新浪
//! 的等价接口口径不同（腾讯分钟线只有价格没有每分钟 OHLC；新浪美股 K 线是
//! 另一个 JSONP 服务），本次不接——**不伪造**，见 `docs/design/market-data.md`。
//!
//! ## 熔断
//!
//! 每个源一个 [`CircuitBreaker`]：
//!
//! ```text
//! 连续失败 N=3 或 429/403 → Open（cooldown 30s）
//! Open 期间直接跳到下一源，不打它
//! cooldown 到期 → HalfOpen：只放一个探测请求
//!   成功 → Closed；失败 → 再 Open（cooldown 翻倍，上限 5 分钟）
//! ```
//!
//! 指标（requests / failures / opens / skips）与最近状态通过
//! [`SourceChain::health`] 暴露给 `/market-data/status`；每次打源都带
//! `market.quote_source` tracing span。
//!
//! ## 缓存
//!
//! 缓存键与源无关（`native:snap:{kind}:{symbols}`），值里记 `source`：一个源
//! 失败切到下一个源成功后，仍然写回同一个键。过期条目在**所有源都失败**时
//! 降级为 `stale: true`（`source: "stale_cache"`），与代理层语义一致。
//!
//! ## 开关
//!
//! `ROOSTBOT_MARKET_SOURCES=tencent,sina,eastmoney` 覆盖默认顺序；取值只认
//! `eastmoney` / `tencent` / `sina`，非法值在构造 provider 时（进程启动）
//! 直接 panic 并给出可读原因，不静默降级。

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tracing::Instrument as _;

use crate::cache::TtlCache;
use crate::eastmoney::{EastmoneyConfig, EastmoneyProvider, ProviderHealth, SNAPSHOT_TTL};
use crate::error::MarketError;
use crate::quote::QuoteBatch;
use crate::secid::normalize_symbol;
use crate::sina::SinaSource;
use crate::tencent::TencentSource;
use crate::transport::{HttpTransport, ReqwestTransport};
use crate::{BarsQuery, InstrumentKind, MarketProvider, SnapshotKind};

/// 覆盖源顺序的环境变量。
pub const SOURCES_ENV: &str = "ROOSTBOT_MARKET_SOURCES";

/// 报价源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuoteSourceKind {
    /// 东方财富（字段最全，默认第一顺位）。
    Eastmoney,
    /// 腾讯（不需要 key，支持批量）。
    Tencent,
    /// 新浪（需要 `Referer`，支持批量）。
    Sina,
}

impl QuoteSourceKind {
    /// 响应 `source` 字段与日志里的名字（也是 `ROOSTBOT_MARKET_SOURCES` 的取值）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eastmoney => "eastmoney",
            Self::Tencent => "tencent",
            Self::Sina => "sina",
        }
    }

    /// 解析配置里的一个 token（大小写不敏感，去空白）。
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "eastmoney" => Some(Self::Eastmoney),
            "tencent" => Some(Self::Tencent),
            "sina" => Some(Self::Sina),
            _ => None,
        }
    }
}

impl fmt::Display for QuoteSourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 默认源顺序：东财 → 腾讯 → 新浪。
#[must_use]
pub fn default_source_order() -> Vec<QuoteSourceKind> {
    vec![
        QuoteSourceKind::Eastmoney,
        QuoteSourceKind::Tencent,
        QuoteSourceKind::Sina,
    ]
}

/// 解析 `ROOSTBOT_MARKET_SOURCES`（`None` = 未配置，用默认顺序）。
///
/// 非法取值 / 空串 / 重复源都返回 `Err`，由 [`SourceChain::from_env`] 在启动时
/// 报错——静默忽略配置会比启动失败更难排查。
pub fn parse_source_order(raw: Option<&str>) -> Result<Vec<QuoteSourceKind>, String> {
    let Some(raw) = raw else {
        return Ok(default_source_order());
    };
    let mut order = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Some(kind) = QuoteSourceKind::parse(token) else {
            return Err(format!(
                "未知的行情源 `{token}`（可选：eastmoney / tencent / sina）"
            ));
        };
        if order.contains(&kind) {
            return Err(format!("行情源 `{}` 重复配置", kind.as_str()));
        }
        order.push(kind);
    }
    if order.is_empty() {
        return Err("至少配置一个行情源（eastmoney / tencent / sina）".to_owned());
    }
    Ok(order)
}

/// 熔断参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerConfig {
    /// 连续失败多少次打开（429 / 403 立即打开，不看这个阈值）。
    pub failure_threshold: u32,
    /// 首次冷却时长。
    pub cooldown: Duration,
    /// 冷却时长上限（半开再失败时翻倍，封顶）。
    pub max_cooldown: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(300),
        }
    }
}

/// 一次打源许可。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// 闭合状态，正常请求。
    Admit,
    /// 冷却到期，放一个探测请求。
    Probe,
    /// 熔断打开 / 已有探测在飞，跳过这个源。
    Skip,
}

/// 熔断状态机。
#[derive(Debug, Clone, Copy)]
enum BreakerState {
    Closed { failures: u32 },
    Open { until: Instant, cooldown: Duration },
    HalfOpen { cooldown: Duration },
}

impl BreakerState {
    const fn name(self) -> &'static str {
        match self {
            Self::Closed { .. } => "closed",
            Self::Open { .. } => "open",
            Self::HalfOpen { .. } => "half_open",
        }
    }

    const fn cooldown(self, default: Duration) -> Duration {
        match self {
            Self::Closed { .. } => default,
            Self::Open { cooldown, .. } | Self::HalfOpen { cooldown } => cooldown,
        }
    }
}

/// 单个源的熔断器。
#[derive(Debug)]
pub struct CircuitBreaker {
    source: QuoteSourceKind,
    config: BreakerConfig,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    state: BreakerState,
    consecutive_failures: u32,
    requests: u64,
    failures: u64,
    opens: u64,
    skips: u64,
    last_status: Option<u16>,
    last_error: Option<String>,
    last_success_at: Option<DateTime<Utc>>,
    last_failure_at: Option<DateTime<Utc>>,
}

impl CircuitBreaker {
    /// 按配置构造一个闭合的熔断器。
    #[must_use]
    pub fn new(source: QuoteSourceKind, config: BreakerConfig) -> Self {
        Self {
            source,
            config,
            inner: Mutex::new(Inner {
                state: BreakerState::Closed { failures: 0 },
                consecutive_failures: 0,
                requests: 0,
                failures: 0,
                opens: 0,
                skips: 0,
                last_status: None,
                last_error: None,
                last_success_at: None,
                last_failure_at: None,
            }),
        }
    }

    /// 当前是否放行（链上调用；push2ex 单源熔断复用同一状态机）。
    pub(crate) fn admit(&self) -> Admission {
        self.admit_at(Instant::now())
    }

    /// 记录一次成功（链上调用；push2ex 单源熔断复用同一状态机）。
    pub(crate) fn record_success(&self) {
        self.record_success_at();
    }

    /// 记录一次失败（链上调用；push2ex 单源熔断复用同一状态机）。
    /// `force_open` = 429 / 403。
    pub(crate) fn record_failure(&self, status: Option<u16>, error: &str, force_open: bool) {
        self.record_failure_at(Instant::now(), status, error, force_open);
    }

    fn admit_at(&self, now: Instant) -> Admission {
        let Ok(mut inner) = self.inner.lock() else {
            return Admission::Skip;
        };
        match inner.state {
            BreakerState::Closed { .. } => {
                inner.requests = inner.requests.saturating_add(1);
                Admission::Admit
            }
            BreakerState::Open { until, cooldown } if now >= until => {
                inner.state = BreakerState::HalfOpen { cooldown };
                inner.requests = inner.requests.saturating_add(1);
                tracing::info!(
                    source = self.source.as_str(),
                    "行情源冷却结束，放一个探测请求（half-open）"
                );
                Admission::Probe
            }
            BreakerState::Open { .. } | BreakerState::HalfOpen { .. } => {
                inner.skips = inner.skips.saturating_add(1);
                Admission::Skip
            }
        }
    }

    fn record_success_at(&self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let was_open = matches!(inner.state, BreakerState::HalfOpen { .. });
        inner.state = BreakerState::Closed { failures: 0 };
        inner.consecutive_failures = 0;
        inner.last_success_at = Some(Utc::now());
        if was_open {
            tracing::info!(source = self.source.as_str(), "行情源探测成功，熔断关闭");
        }
    }

    fn record_failure_at(&self, now: Instant, status: Option<u16>, error: &str, force_open: bool) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.failures = inner.failures.saturating_add(1);
        inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
        inner.last_status = status;
        inner.last_error = Some(error.to_owned());
        inner.last_failure_at = Some(Utc::now());
        match inner.state {
            BreakerState::Closed { failures } => {
                let failures = failures.saturating_add(1);
                if force_open || failures >= self.config.failure_threshold {
                    inner.opens = inner.opens.saturating_add(1);
                    inner.state = BreakerState::Open {
                        until: now + self.config.cooldown,
                        cooldown: self.config.cooldown,
                    };
                    tracing::warn!(
                        source = self.source.as_str(),
                        failures,
                        cooldown_secs = self.config.cooldown.as_secs(),
                        "行情源连续失败，熔断打开"
                    );
                } else {
                    inner.state = BreakerState::Closed { failures };
                }
            }
            BreakerState::HalfOpen { cooldown } => {
                // 探测失败：冷却翻倍（封顶），重新打开。
                let next = (cooldown * 2).min(self.config.max_cooldown);
                inner.opens = inner.opens.saturating_add(1);
                inner.state = BreakerState::Open {
                    until: now + next,
                    cooldown: next,
                };
                tracing::warn!(
                    source = self.source.as_str(),
                    cooldown_secs = next.as_secs(),
                    "行情源探测失败，熔断重新打开并退避"
                );
            }
            BreakerState::Open { cooldown, .. } => {
                // 打开前已在飞行的请求失败：保留打开状态，顺带把截止时间往后推。
                inner.state = BreakerState::Open {
                    until: now + cooldown,
                    cooldown,
                };
            }
        }
    }

    /// 指标快照（`/market-data/status` 用）。
    #[must_use]
    pub fn health(&self) -> SourceHealth {
        let Ok(inner) = self.inner.lock() else {
            return SourceHealth {
                source: self.source.as_str(),
                state: "open",
                requests: 0,
                failures: 0,
                opens: 0,
                skips: 0,
                consecutive_failures: 0,
                cooldown_secs: self.config.cooldown.as_secs(),
                last_status: None,
                last_error: Some("熔断器锁被毒化".to_owned()),
                last_success_at: None,
            };
        };
        SourceHealth {
            source: self.source.as_str(),
            state: inner.state.name(),
            requests: inner.requests,
            failures: inner.failures,
            opens: inner.opens,
            skips: inner.skips,
            consecutive_failures: inner.consecutive_failures,
            cooldown_secs: inner.state.cooldown(self.config.cooldown).as_secs(),
            last_status: inner.last_status,
            last_error: inner.last_error.clone(),
            last_success_at: inner.last_success_at,
        }
    }
}

/// 一个源的指标快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceHealth {
    /// `eastmoney` / `tencent` / `sina`。
    pub source: &'static str,
    /// `closed` / `open` / `half_open`。
    pub state: &'static str,
    /// 真正打到上游的次数（被熔断跳过的不算）。
    pub requests: u64,
    /// 失败次数。
    pub failures: u64,
    /// 熔断打开次数。
    pub opens: u64,
    /// 因熔断打开被跳过的次数。
    pub skips: u64,
    /// 连续失败次数。
    pub consecutive_failures: u32,
    /// 当前冷却时长（秒）。
    pub cooldown_secs: u64,
    /// 上游 HTTP 状态（网络错误为 `None`）。
    pub last_status: Option<u16>,
    /// 最近一次失败原因。
    pub last_error: Option<String>,
    /// 最近一次成功时间。
    pub last_success_at: Option<DateTime<Utc>>,
}

/// 一个报价适配器（东财 / 腾讯 / 新浪各一个实例）。
#[async_trait]
pub trait QuoteAdapter: Send + Sync + fmt::Debug {
    /// 数据源标识。
    fn kind(&self) -> QuoteSourceKind;

    /// 批量报价。映射不出来的标的直接跳过；一个都没有时返回
    /// [`MarketError::NotFound`]（不计入熔断失败）。
    async fn quotes(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<QuoteBatch, MarketError>;
}

/// 东财适配器：走 provider 的**无缓存**取数，缓存与 stale 由链统一负责。
#[derive(Debug)]
struct EastmoneyAdapter {
    provider: Arc<EastmoneyProvider>,
}

#[async_trait]
impl QuoteAdapter for EastmoneyAdapter {
    fn kind(&self) -> QuoteSourceKind {
        QuoteSourceKind::Eastmoney
    }

    async fn quotes(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<QuoteBatch, MarketError> {
        self.provider.quotes_uncached(kind, symbols).await
    }
}

/// 一个源槽位：适配器 + 自己的熔断器。
#[derive(Debug)]
struct Slot {
    adapter: Arc<dyn QuoteAdapter>,
    breaker: CircuitBreaker,
}

/// 链级健康度（与 [`ProviderHealth`] 的第一层字段对应）。
#[derive(Debug, Default)]
struct ChainHealth {
    consecutive_failures: u32,
    last_status: Option<u16>,
    last_error: Option<String>,
    last_success_at: Option<DateTime<Utc>>,
    last_failure_at: Option<DateTime<Utc>>,
}

/// 链配置。
#[derive(Debug, Clone)]
pub struct ChainConfig {
    /// 源顺序。
    pub order: Vec<QuoteSourceKind>,
    /// 默认熔断参数（所有源共用）。
    pub breaker: BreakerConfig,
    /// 单源覆盖（例如东财更容易被限流，可以给它更长的冷却）。
    pub breaker_overrides: Vec<(QuoteSourceKind, BreakerConfig)>,
    /// 报价缓存 TTL（与东财 provider 同一取值）。
    pub snapshot_ttl: Duration,
    /// 缓存条数上限。
    pub cache_capacity: usize,
}

impl Default for ChainConfig {
    fn default() -> Self {
        Self {
            order: default_source_order(),
            breaker: BreakerConfig::default(),
            breaker_overrides: Vec::new(),
            snapshot_ttl: SNAPSHOT_TTL,
            cache_capacity: 2048,
        }
    }
}

impl ChainConfig {
    /// 某个源实际使用的熔断参数：单源覆盖优先，否则用默认值。
    #[must_use]
    pub fn breaker_for(&self, kind: QuoteSourceKind) -> BreakerConfig {
        self.breaker_overrides
            .iter()
            .find(|(source, _)| *source == kind)
            .map_or(self.breaker, |(_, config)| *config)
    }

    /// 从环境读源顺序（非法值返回 `Err`，由 [`SourceChain::from_env`] 启动报错）。
    pub fn from_env() -> Result<Self, String> {
        let raw = std::env::var(SOURCES_ENV).ok();
        Ok(Self {
            order: parse_source_order(raw.as_deref())?,
            ..Self::default()
        })
    }
}

/// 多源行情 provider：报价走源链，其它能力委托给东财。
#[derive(Debug)]
pub struct SourceChain {
    slots: Vec<Slot>,
    primary: Arc<EastmoneyProvider>,
    cache: TtlCache,
    config: ChainConfig,
    health: Mutex<ChainHealth>,
}

impl SourceChain {
    /// 生产构造：读 `ROOSTBOT_MARKET_SOURCES`，配置非法就在启动时报错。
    ///
    /// # Panics
    ///
    /// `ROOSTBOT_MARKET_SOURCES` 取值非法时 panic（启动失败），不静默降级。
    #[must_use]
    pub fn from_env() -> Self {
        let config =
            ChainConfig::from_env().unwrap_or_else(|err| panic!("{SOURCES_ENV} 配置非法：{err}"));
        let transport: Arc<dyn HttpTransport> = Arc::new(ReqwestTransport::from_env());
        Self::with_transport(transport, config)
    }

    /// 三个源共用同一个传输层 / 连接池（测试注入假传输）。
    #[must_use]
    pub fn with_transport(transport: Arc<dyn HttpTransport>, config: ChainConfig) -> Self {
        let primary = Arc::new(EastmoneyProvider::with_transport(
            Arc::clone(&transport),
            EastmoneyConfig::default(),
        ));
        Self::with_primary(primary, transport, config)
    }

    /// 东财 provider 由调用方注入（复用它的配置 / 缓存）。
    #[must_use]
    #[allow(clippy::needless_pass_by_value)] // config 按值收下并整体存入 Self
    pub fn with_primary(
        primary: Arc<EastmoneyProvider>,
        transport: Arc<dyn HttpTransport>,
        config: ChainConfig,
    ) -> Self {
        let slots = config
            .order
            .iter()
            .map(|kind| {
                let adapter: Arc<dyn QuoteAdapter> = match kind {
                    QuoteSourceKind::Eastmoney => Arc::new(EastmoneyAdapter {
                        provider: Arc::clone(&primary),
                    }),
                    QuoteSourceKind::Tencent => {
                        Arc::new(TencentSource::new(Arc::clone(&transport)))
                    }
                    QuoteSourceKind::Sina => Arc::new(SinaSource::new(Arc::clone(&transport))),
                };
                Slot {
                    adapter,
                    breaker: CircuitBreaker::new(*kind, config.breaker_for(*kind)),
                }
            })
            .collect();
        Self {
            slots,
            primary,
            cache: TtlCache::new(config.cache_capacity),
            config,
            health: Mutex::new(ChainHealth::default()),
        }
    }

    /// 当前源顺序。
    #[must_use]
    pub fn order(&self) -> &[QuoteSourceKind] {
        &self.config.order
    }

    /// 每源的熔断 / 指标快照。
    #[must_use]
    pub fn sources(&self) -> Vec<SourceHealth> {
        self.slots
            .iter()
            .map(|slot| slot.breaker.health())
            .collect()
    }

    fn record_chain_success(&self) {
        if let Ok(mut health) = self.health.lock() {
            health.consecutive_failures = 0;
            health.last_status = None;
            health.last_error = None;
            health.last_success_at = Some(Utc::now());
        }
    }

    fn record_chain_failure(&self, error: Option<&MarketError>) {
        if let Ok(mut health) = self.health.lock() {
            health.consecutive_failures = health.consecutive_failures.saturating_add(1);
            health.last_failure_at = Some(Utc::now());
            if let Some(error) = error {
                health.last_error = Some(error.to_string());
                health.last_status = match error {
                    MarketError::RateLimited { .. } => Some(429),
                    MarketError::Rejected { status } => Some(*status),
                    MarketError::Upstream { status, .. } => *status,
                    _ => None,
                };
            }
        }
    }

    /// 报价的缓存键：与源无关，标的顺序归一化后排序。
    fn cache_key(kind: SnapshotKind, symbols: &[String]) -> String {
        let mut normalized: Vec<String> = symbols
            .iter()
            .map(|symbol| normalize_symbol(symbol))
            .filter(|symbol| !symbol.is_empty())
            .collect();
        normalized.sort();
        normalized.dedup();
        format!("native:snap:{}:{}", kind.as_str(), normalized.join(","))
    }
}

#[async_trait]
impl MarketProvider for SourceChain {
    async fn market_status(&self) -> Result<Value, MarketError> {
        // 市场状态是本地时钟算的，不需要备源。
        self.primary.market_status().await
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
        let key = Self::cache_key(kind, &symbols);
        if let Some(hit) = self.cache.fresh(&key) {
            return Ok(hit);
        }

        let mut last_error: Option<MarketError> = None;
        for slot in &self.slots {
            let source = slot.adapter.kind();
            if slot.breaker.admit() == Admission::Skip {
                tracing::debug!(source = source.as_str(), "行情源熔断打开，跳过");
                continue;
            }
            let span = tracing::debug_span!("market.quote_source", source = source.as_str());
            let result = slot.adapter.quotes(kind, &symbols).instrument(span).await;
            match result {
                Ok(batch) if !batch.rows.is_empty() => {
                    slot.breaker.record_success();
                    let envelope = quote_envelope(&batch, source);
                    self.cache
                        .store(key, envelope.clone(), self.config.snapshot_ttl);
                    self.record_chain_success();
                    tracing::debug!(
                        source = source.as_str(),
                        count = batch.rows.len(),
                        "行情源命中"
                    );
                    return Ok(envelope);
                }
                Ok(_) => {
                    // 上游 200 但没有可用行：当作"这个源没有这些标的"，不记熔断。
                    last_error.get_or_insert(MarketError::NotFound {
                        symbol: symbols.join(","),
                    });
                }
                Err(err) => {
                    if counts_as_failure(&err) {
                        let status = error_status(&err);
                        slot.breaker
                            .record_failure(status, &err.to_string(), forces_open(&err));
                    }
                    tracing::warn!(
                        source = source.as_str(),
                        error = %err,
                        "行情源失败，尝试下一个"
                    );
                    last_error = Some(err);
                }
            }
        }

        self.record_chain_failure(last_error.as_ref());
        if let Some(stale) = self.cache.expired(&key) {
            tracing::warn!(key, "所有行情源都失败，返回过期缓存（stale）");
            return Ok(stale);
        }
        Err(last_error
            .unwrap_or_else(|| MarketError::upstream("所有行情源都不可用（熔断打开且没有缓存）")))
    }

    async fn intraday(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        interval: &str,
    ) -> Result<Value, MarketError> {
        self.primary.intraday(kind, symbol, interval).await
    }

    async fn daily(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        days: u32,
    ) -> Result<Value, MarketError> {
        self.primary.daily(kind, symbol, days).await
    }

    async fn daily_range(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        self.primary.daily_range(kind, symbol, from, to).await
    }

    async fn bars(&self, instrument: &str, query: &BarsQuery) -> Result<Value, MarketError> {
        self.primary.bars(instrument, query).await
    }

    async fn details(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        limit: u32,
    ) -> Result<Value, MarketError> {
        // 逐笔只有东财有（腾讯 / 新浪没有等价接口），和分时 / 日线一样走单源。
        self.primary.details(kind, symbol, limit).await
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Value, MarketError> {
        self.primary.search(query, limit).await
    }

    async fn overview(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError> {
        self.primary.overview(kind, symbol).await
    }

    async fn analyst_data(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError> {
        self.primary.analyst_data(kind, symbol).await
    }

    async fn earnings_calendar(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        self.primary.earnings_calendar(from, to).await
    }

    async fn names(&self, symbols: &[String]) -> Result<Value, MarketError> {
        self.primary.names(symbols).await
    }

    // A 股聚合只有东财（push2 clist）有数据源，链上仍走 primary；
    // 腾讯 / 新浪的等价列表口径不同，P0 不接（ADR 0019「上游事实核对」）。

    async fn ashare_breadth(&self) -> Result<Value, MarketError> {
        self.primary.ashare_breadth().await
    }

    async fn ashare_rank(
        &self,
        field: crate::RankField,
        order: crate::RankOrder,
        limit: usize,
    ) -> Result<Value, MarketError> {
        self.primary.ashare_rank(field, order, limit).await
    }

    async fn ashare_sectors(
        &self,
        kind: crate::SectorKind,
        limit: usize,
    ) -> Result<Value, MarketError> {
        self.primary.ashare_sectors(kind, limit).await
    }

    async fn ashare_volume_surge(&self, days: u32, limit: usize) -> Result<Value, MarketError> {
        self.primary.ashare_volume_surge(days, limit).await
    }

    // push2ex 的池子 / 盘口异动同样只有东财有数据源，与上面的聚合一样委托 primary。

    async fn ashare_limit_pools(
        &self,
        kind: crate::push2ex::LimitPoolKind,
    ) -> Result<Value, MarketError> {
        self.primary.ashare_limit_pools(kind).await
    }

    async fn ashare_yesterday_limit_up_pool(&self) -> Result<Value, MarketError> {
        self.primary.ashare_yesterday_limit_up_pool().await
    }

    async fn ashare_unusual(
        &self,
        kinds: &[crate::push2ex::UnusualKind],
        limit: usize,
    ) -> Result<Value, MarketError> {
        self.primary.ashare_unusual(kinds, limit).await
    }

    async fn ashare_combo_risk(
        &self,
        symbols: &[String],
        weights: &[f64],
        days: u32,
        benchmark: &str,
    ) -> Result<Value, MarketError> {
        self.primary
            .ashare_combo_risk(symbols, weights, days, benchmark)
            .await
    }

    fn health(&self) -> ProviderHealth {
        let chain = self.health.lock().map_or_else(
            |_| ChainHealth::default(),
            |health| ChainHealth {
                consecutive_failures: health.consecutive_failures,
                last_status: health.last_status,
                last_error: health.last_error.clone(),
                last_success_at: health.last_success_at,
                last_failure_at: health.last_failure_at,
            },
        );
        ProviderHealth {
            consecutive_failures: chain.consecutive_failures,
            last_status: chain.last_status,
            last_error: chain.last_error,
            last_success_at: chain.last_success_at,
            last_failure_at: chain.last_failure_at,
            sources: self.sources(),
        }
    }
}

/// 一次成功的批量报价 → 与东财一致的扁平信封。
fn quote_envelope(batch: &QuoteBatch, source: QuoteSourceKind) -> Value {
    json!({
        "as_of": crate::parse::rfc3339_in(batch.as_of, batch.tz),
        "snapshots": batch.rows,
        "count": batch.rows.len(),
        "stale": false,
        "source": source.as_str(),
    })
}

/// 该错误是否计入熔断失败。
///
/// `NotFound` 是"这个源没有这些标的"（映射不到 / 上游空串），不是源故障；
/// `Unavailable` 是能力不覆盖。把它们计入熔断会让覆盖不足的源被误熔断。
const fn counts_as_failure(error: &MarketError) -> bool {
    !matches!(
        error,
        MarketError::NotFound { .. } | MarketError::Unavailable { .. }
    )
}

/// 429 / 403 立即打开熔断，不等阈值。
const fn forces_open(error: &MarketError) -> bool {
    matches!(
        error,
        MarketError::RateLimited { .. } | MarketError::Rejected { status: 403 | 429 }
    )
}

const fn error_status(error: &MarketError) -> Option<u16> {
    match error {
        MarketError::RateLimited { .. } => Some(429),
        MarketError::Rejected { status } => Some(*status),
        MarketError::Upstream { status, .. } => *status,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breaker(config: BreakerConfig) -> CircuitBreaker {
        CircuitBreaker::new(QuoteSourceKind::Eastmoney, config)
    }

    fn test_config() -> BreakerConfig {
        BreakerConfig {
            failure_threshold: 3,
            cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(300),
        }
    }

    #[test]
    fn source_order_parsing() {
        assert_eq!(
            parse_source_order(None).expect("默认"),
            default_source_order()
        );
        assert_eq!(
            parse_source_order(Some(" tencent , sina , eastmoney ")).expect("覆盖"),
            vec![
                QuoteSourceKind::Tencent,
                QuoteSourceKind::Sina,
                QuoteSourceKind::Eastmoney
            ]
        );
        assert!(parse_source_order(Some("tencent,yahoo")).is_err(), "未知源");
        assert!(parse_source_order(Some("")).is_err(), "空配置");
        assert!(
            parse_source_order(Some("tencent,tencent")).is_err(),
            "重复源"
        );
        assert!(
            parse_source_order(Some("EASTMONEY")).is_ok(),
            "大小写不敏感"
        );
    }

    #[test]
    fn breaker_opens_after_three_consecutive_failures() {
        let breaker = breaker(test_config());
        let base = Instant::now();
        for attempt in 1..=2 {
            assert_eq!(breaker.admit_at(base), Admission::Admit);
            breaker.record_failure_at(base, Some(500), "5xx", false);
            assert_eq!(
                breaker.health().state,
                "closed",
                "第 {attempt} 次还没到阈值"
            );
        }
        assert_eq!(breaker.admit_at(base), Admission::Admit);
        breaker.record_failure_at(base, Some(500), "5xx", false);
        let health = breaker.health();
        assert_eq!(health.state, "open");
        assert_eq!(health.opens, 1);
        assert_eq!(health.consecutive_failures, 3);
        assert_eq!(breaker.admit_at(base), Admission::Skip, "打开期间不打上游");
        assert_eq!(breaker.health().skips, 1);
    }

    #[test]
    fn breaker_opens_immediately_on_rate_limit() {
        let breaker = breaker(test_config());
        let base = Instant::now();
        assert_eq!(breaker.admit_at(base), Admission::Admit);
        breaker.record_failure_at(base, Some(429), "限流", true);
        assert_eq!(breaker.health().state, "open", "429 不等阈值");
        assert_eq!(breaker.health().cooldown_secs, 30);
    }

    #[test]
    fn breaker_half_opens_then_closes_on_success() {
        let breaker = breaker(test_config());
        let base = Instant::now();
        for _ in 0..3 {
            assert_eq!(breaker.admit_at(base), Admission::Admit);
            breaker.record_failure_at(base, Some(500), "5xx", false);
        }
        assert_eq!(breaker.health().state, "open");

        let later = base + Duration::from_secs(31);
        assert_eq!(breaker.admit_at(later), Admission::Probe, "冷却到期放探测");
        assert_eq!(breaker.health().state, "half_open");
        assert_eq!(
            breaker.admit_at(later),
            Admission::Skip,
            "半开期间只放一个探测"
        );

        breaker.record_success_at();
        let health = breaker.health();
        assert_eq!(health.state, "closed");
        assert_eq!(health.consecutive_failures, 0);
    }

    #[test]
    fn breaker_half_open_failure_doubles_cooldown_up_to_the_cap() {
        let breaker = breaker(BreakerConfig {
            failure_threshold: 1,
            cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(300),
        });
        let mut now = Instant::now();
        assert_eq!(breaker.admit_at(now), Admission::Admit);
        breaker.record_failure_at(now, Some(500), "5xx", false);
        assert_eq!(breaker.health().cooldown_secs, 30);

        for expected in [60_u64, 120, 240, 300, 300] {
            now += Duration::from_secs(3600);
            assert_eq!(breaker.admit_at(now), Admission::Probe);
            breaker.record_failure_at(now, Some(500), "5xx", false);
            let health = breaker.health();
            assert_eq!(health.state, "open");
            assert_eq!(health.cooldown_secs, expected, "退避翻倍并封顶 300s");
        }
    }

    #[test]
    fn breaker_config_can_be_overridden_per_source() {
        let fast = BreakerConfig {
            failure_threshold: 5,
            cooldown: Duration::from_secs(10),
            max_cooldown: Duration::from_secs(20),
        };
        let chain = ChainConfig {
            breaker_overrides: vec![(QuoteSourceKind::Tencent, fast)],
            ..ChainConfig::default()
        };
        assert_eq!(chain.breaker_for(QuoteSourceKind::Tencent), fast);
        assert_eq!(
            chain.breaker_for(QuoteSourceKind::Eastmoney),
            BreakerConfig::default(),
            "没有覆盖的源用默认值"
        );
    }

    #[test]
    fn not_found_and_unavailable_do_not_trip_the_breaker() {
        assert!(!counts_as_failure(&MarketError::NotFound {
            symbol: "NOPE".to_owned()
        }));
        assert!(!counts_as_failure(&MarketError::Unavailable {
            code: "x",
            message: "y".to_owned()
        }));
        assert!(counts_as_failure(&MarketError::RateLimited {
            retry_after_secs: 1
        }));
        assert!(forces_open(&MarketError::Rejected { status: 403 }));
        assert!(!forces_open(&MarketError::Rejected { status: 404 }));
    }
}

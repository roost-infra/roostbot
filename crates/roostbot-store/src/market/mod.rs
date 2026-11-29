//! 行情 / 新闻的**代理层存储**：上游响应缓存 + 本实例观察到的上游健康度。
//!
//! 这一层不拥有行情数据（那仍然是上游的事实），只保存：
//! - 最近一次响应（`market_cache`，迁移 `0012_market_data.sql`）；
//! - 上游健康度（连续失败数 / 最近状态 / `Retry-After`），供
//!   `GET /api/v1/market-data/status` 如实回显。
//!
//! 健康度**按实例**保存在进程内：多副本时每台机器报告的是"我自己最近观察到的
//! 上游状态"，不做分布式共识——那是上游服务自己的职责。
//!
//! 缓存命中且未过期时，调用方**不得**访问上游；过期条目仍可读出，但调用方必须
//! 以 `stale: true` + 原始 `as_of` 返回（见 `docs/contracts/market-data.md`）。

pub mod memory;
pub mod pg;

pub use memory::MemoryMarketStore;
pub use pg::PgMarketStore;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use thiserror::Error;

/// 一条缓存：`key` 之下的最近一次上游响应。
#[derive(Debug, Clone, PartialEq)]
pub struct MarketCacheEntry {
    pub key: String,
    /// 原样保存的上游响应体。
    pub payload: serde_json::Value,
    /// **数据时间**：上游响应里的 `as_of`，缺失时用收到响应的时间。
    pub as_of: DateTime<Utc>,
    /// 本层认为它"新鲜"到的时刻；过期后仍可作为 stale 回退。
    pub expires_at: DateTime<Utc>,
}

/// A 股池子历史的一行（迁移 `0049_market_limit_pools.sql`，ADR 0030）。
///
/// 池子是**我们自己的事实**：push2ex 只给当天，历史只能来自本地库。
/// 单位与上游一致：金额是**元**；`change_pct` / `turnover_rate` / `amplitude` 是
/// **百分数**（`10.01` = +10.01%）；缺失字段是 `None`（上游 `-` 表示缺失，不补 0）。
#[derive(Debug, Clone, PartialEq)]
pub struct LimitPoolRow {
    /// 实际数据日（上游 `qdate` 折算的日期）。
    pub pool_date: NaiveDate,
    /// `up` / `down` / `broken`（与 `LimitPoolKind` 的外部值一致）。
    pub kind: String,
    pub symbol: String,
    pub name: String,
    /// 东财 market（0 = 深 / 1 = 沪 / 2 = 北）。
    pub market: Option<i16>,
    /// 价格，元。
    pub price: Option<f64>,
    /// 涨跌幅，百分数。
    pub change_pct: Option<f64>,
    /// 成交额，元。
    pub amount: Option<f64>,
    /// 换手率，百分数。
    pub turnover_rate: Option<f64>,
    /// 流通市值，元。
    pub float_market_cap: Option<f64>,
    /// 总市值，元。
    pub total_market_cap: Option<f64>,
    /// 连板数（跌停池是连续跌停数）。
    pub boards: Option<i32>,
    /// 首次封板时间 `HH:MM:SS`。
    pub first_seal_time: Option<String>,
    /// 最后封板时间 `HH:MM:SS`。
    pub last_seal_time: Option<String>,
    /// 封单额，元。
    pub seal_amount: Option<f64>,
    /// 炸板次数（跌停池是开板次数）。
    pub broken_times: Option<i32>,
    /// 涨停价 / 跌停价，元（炸板池）。
    pub limit_price: Option<f64>,
    /// 振幅，百分数（炸板池）。
    pub amplitude: Option<f64>,
    /// 市盈率（跌停池）。
    pub pe_ratio: Option<f64>,
    pub industry: Option<String>,
    /// 涨停统计 `{days, times}`（原样保存上游 `zttj`）。
    pub limit_stat: Option<serde_json::Value>,
    /// 抓取时刻（本层收到该快照的时间，用于观测；不是上游数据时间）。
    pub captured_at: DateTime<Utc>,
}

/// 一天的情绪指标行（迁移 `0049_market_limit_pools.sql`，ADR 0030）。
///
/// 比率字段是**小数**（`0.9085` = 90.85%）；判空指标是 `None`，不用 0 冒充。
#[derive(Debug, Clone, PartialEq)]
pub struct SentimentRow {
    pub pool_date: NaiveDate,
    pub limit_up_count: i32,
    pub limit_down_count: i32,
    pub broken_count: i32,
    /// `limit_up_count + broken_count`（两个池子对同一交易日互斥）。
    pub touched_count: i32,
    /// 涨停池 `boards` 最大值；池空 → 0。
    pub max_boards: i32,
    /// `[{boards, count}]`，按 `boards` 升序、只含 `count > 0` 的梯队。
    pub board_distribution: serde_json::Value,
    /// 封板率 = 封住 / 触板；触板 0 家 → `None`。
    pub seal_rate: Option<f64>,
    /// 晋级率 = 今日涨停池 `boards>=2` 家数 / 昨日涨停池家数；无昨日池 → `None`。
    pub promotion_rate: Option<f64>,
    /// 昨日涨停池今日 `zdp` 均值 / 100（小数）；无昨日池 → `None`。
    pub yesterday_limit_up_premium: Option<f64>,
    /// 昨日涨停池中今日 `zdp<0` 的家数占比（0..1）；无昨日池 → `None`。
    pub losing_effect: Option<f64>,
    /// 昨日涨停池家数；无昨日池 → `None`。
    pub yesterday_limit_up_count: Option<i32>,
    /// 这些数字对应的数据时间（四个池子里最早的那个 `as_of`，见路由层）。
    pub as_of: DateTime<Utc>,
    pub stale: bool,
    pub source: String,
    /// 本行计算时刻（随盘中刷新）。
    pub computed_at: DateTime<Utc>,
}

/// 上游健康度。取值与 `docs/contracts/market-data.md` 的 `upstream` 字段一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpstreamState {
    /// 最近一次请求成功（或尚无失败记录）。
    Ok,
    /// 有失败但还不连续（1–2 次），或上游要求退避。
    Degraded,
    /// 连续失败达到阈值（≥ 3 次），或根本没有配置上游。
    Down,
}

impl UpstreamState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Degraded => "degraded",
            Self::Down => "down",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ok" => Some(Self::Ok),
            "degraded" => Some(Self::Degraded),
            "down" => Some(Self::Down),
            _ => None,
        }
    }
}

impl std::fmt::Display for UpstreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 上连续失败达到这个次数就判定为 `down`。
pub const DOWN_AFTER_FAILURES: u32 = 3;

/// 本实例观察到的上游状态（`GET /market-data/status` 的数据源）。
#[derive(Debug, Clone, PartialEq)]
pub struct MarketHealth {
    pub upstream: UpstreamState,
    pub consecutive_failures: u32,
    /// 上游 HTTP 状态码；网络错误时为 `None`。
    pub last_status: Option<u16>,
    /// 最近一次失败的简述（不含上游 URL、密钥等敏感信息）。
    pub last_error: Option<String>,
    /// 上游 429 的 `Retry-After`；退避期间不再打上游。
    pub retry_after_secs: Option<u64>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
}

impl Default for MarketHealth {
    fn default() -> Self {
        Self {
            upstream: UpstreamState::Ok,
            consecutive_failures: 0,
            last_status: None,
            last_error: None,
            retry_after_secs: None,
            last_success_at: None,
            last_failure_at: None,
        }
    }
}

impl MarketHealth {
    /// `Retry-After` 退避截止时刻；没有退避时为 `None`。
    #[must_use]
    pub fn cooldown_until(&self) -> Option<DateTime<Utc>> {
        let retry = self.retry_after_secs?;
        let last = self.last_failure_at?;
        // `u64` 秒可能超出 `chrono` 的范围（恶意上游给 10^18）；饱和到 i64 秒。
        let secs = i64::try_from(retry).unwrap_or(i64::MAX);
        last.checked_add_signed(chrono::Duration::seconds(secs))
    }

    /// 当前是否处于退避窗口内。
    #[must_use]
    pub fn in_cooldown(&self, now: DateTime<Utc>) -> bool {
        self.cooldown_until().is_some_and(|until| now < until)
    }

    /// 记一次成功：连续失败清零、退避解除。
    fn record_success(&mut self, status: u16, at: DateTime<Utc>) {
        self.upstream = UpstreamState::Ok;
        self.consecutive_failures = 0;
        self.last_status = Some(status);
        self.last_error = None;
        self.retry_after_secs = None;
        self.last_success_at = Some(at);
    }

    /// 记一次失败：连续失败 +1；1–2 次是 `degraded`，≥ 3 次是 `down`。
    fn record_failure(&mut self, failure: &UpstreamFailure) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.upstream = if self.consecutive_failures >= DOWN_AFTER_FAILURES {
            UpstreamState::Down
        } else {
            UpstreamState::Degraded
        };
        self.last_status = failure.status;
        self.last_error = Some(failure.error.clone());
        self.retry_after_secs = failure.retry_after_secs;
        self.last_failure_at = Some(failure.at);
    }
}

/// 一次上游失败的输入（由代理层填，存储层不解析 HTTP）。
#[derive(Debug, Clone)]
pub struct UpstreamFailure {
    /// 上游状态码；连接失败 / 超时为 `None`。
    pub status: Option<u16>,
    /// 简短原因（只用于观测，不要塞上游地址或密钥）。
    pub error: String,
    /// 上游要求客户端等待的秒数（来自 `Retry-After`）。
    pub retry_after_secs: Option<u64>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Error)]
pub enum MarketStoreError {
    #[error("行情缓存不可用: {0}")]
    Unavailable(String),
}

/// 行情代理层的存储接口。实现见 [`MemoryMarketStore`] 与 [`PgMarketStore`]。
#[async_trait]
pub trait MarketStore: Send + Sync + std::fmt::Debug {
    /// 读缓存（可能是过期条目；是否新鲜由调用方判断）。
    async fn get(&self, key: &str) -> Result<Option<MarketCacheEntry>, MarketStoreError>;

    /// 覆盖写入缓存（同一个 key 只保留最新响应）。
    async fn put(&self, entry: MarketCacheEntry) -> Result<(), MarketStoreError>;

    /// 本实例观察到的上游健康度。
    async fn upstream_health(&self) -> Result<MarketHealth, MarketStoreError>;

    /// 记一次上游成功，返回更新后的健康度。
    async fn record_success(
        &self,
        status: u16,
        at: DateTime<Utc>,
    ) -> Result<MarketHealth, MarketStoreError>;

    /// 记一次上游失败，返回更新后的健康度。
    async fn record_failure(
        &self,
        failure: UpstreamFailure,
    ) -> Result<MarketHealth, MarketStoreError>;

    // ---------------------------------------------------- A 股池子 / 情绪历史
    //
    // ADR 0030 决策 3：历史落 PG。池子写入**整组替换**（同一 `(pool_date, kind)`
    // 先删后写、单事务），情绪按 `pool_date` upsert；读接口只读本地，不访问上游。

    /// **整组替换**一批池子行：同一 `(pool_date, kind)` 的旧行先删后写（单事务）。
    ///
    /// 调用方一次传同一批快照（通常是一天一个 kind）；空切片是 no-op。
    /// 为什么不能只 upsert：盘中成员会跨池迁移（炸板回封），只 upsert 会让同一只
    /// 股票同时留在两个池子里，封板率自相矛盾（ADR 0030 决策 3）。
    async fn replace_limit_pool_rows(&self, rows: &[LimitPoolRow]) -> Result<(), MarketStoreError>;

    /// 读某个池子在某个交易日的全部成员（只读本地历史）。
    ///
    /// 顺序固定：`boards` 降序 → `change_pct` 降序 → `symbol` 升序，两个实现一致。
    /// 无该 `(kind, date)` 的行时返回**空 Vec**（路由层翻成 404）。
    async fn limit_pool_rows(
        &self,
        kind: &str,
        date: NaiveDate,
    ) -> Result<Vec<LimitPoolRow>, MarketStoreError>;

    /// 写入 / 覆盖一天的情绪行（同一天以最后一次计算为准）。
    async fn upsert_sentiment_row(&self, row: &SentimentRow) -> Result<(), MarketStoreError>;

    /// 最近 `limit` 个交易日的情绪行，按 `pool_date` **升序**返回（趋势图顺序）。
    async fn sentiment_row_history(
        &self,
        limit: usize,
    ) -> Result<Vec<SentimentRow>, MarketStoreError>;
}

/// 把健康度应用到内存实现（Postgres 实现共用同一套状态机）。
pub(crate) fn apply_success(health: &mut MarketHealth, status: u16, at: DateTime<Utc>) {
    health.record_success(status, at);
}

/// 见 [`apply_success`]。
pub(crate) fn apply_failure(health: &mut MarketHealth, failure: &UpstreamFailure) {
    health.record_failure(failure);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).single().unwrap()
    }

    fn failure(status: u16) -> UpstreamFailure {
        UpstreamFailure {
            status: Some(status),
            error: format!("upstream {status}"),
            retry_after_secs: None,
            at: at(100),
        }
    }

    #[test]
    fn failures_escalate_from_degraded_to_down() {
        let mut health = MarketHealth::default();
        apply_failure(&mut health, &failure(500));
        assert_eq!(health.upstream, UpstreamState::Degraded);
        apply_failure(&mut health, &failure(500));
        assert_eq!(health.upstream, UpstreamState::Degraded);
        apply_failure(&mut health, &failure(500));
        assert_eq!(health.upstream, UpstreamState::Down);
        assert_eq!(health.consecutive_failures, 3);

        apply_success(&mut health, 200, at(200));
        assert_eq!(health.upstream, UpstreamState::Ok);
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.last_success_at, Some(at(200)));
    }

    #[test]
    fn retry_after_sets_a_cooldown_window() {
        let mut health = MarketHealth::default();
        let mut limited = failure(429);
        limited.retry_after_secs = Some(30);
        apply_failure(&mut health, &limited);

        assert_eq!(health.upstream, UpstreamState::Degraded);
        assert_eq!(health.cooldown_until(), Some(at(130)));
        assert!(health.in_cooldown(at(100)));
        assert!(health.in_cooldown(at(129)));
        assert!(!health.in_cooldown(at(130)));
    }

    #[test]
    fn upstream_states_round_trip_and_display() {
        for state in [
            UpstreamState::Ok,
            UpstreamState::Degraded,
            UpstreamState::Down,
        ] {
            assert_eq!(UpstreamState::parse(state.as_str()), Some(state));
        }
        assert_eq!(UpstreamState::parse("unknown"), None);
    }
}

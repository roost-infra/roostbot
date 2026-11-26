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
use chrono::{DateTime, Utc};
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

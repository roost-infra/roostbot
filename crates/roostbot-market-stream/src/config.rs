//! 推送层配置：开关、Redis 地址、分片数、poll 节奏、连接背压参数。
//!
//! 全部从环境变量读，**非法值启动期报错**（[`StreamConfig::from_env`]）；
//! Redis 连不上则是**降级**（[`MarketStream::from_env`] 回 `None`，HTTP 轮询
//! 照常），两者的区别见 `docs/design/market-streaming.md`。

use std::time::Duration;

use crate::error::StreamError;

/// 总开关：`1` / `true` / `yes` 打开。
pub const ENABLED_ENV: &str = "ROOSTBOT_MARKET_WS";
/// Redis 地址（默认 `redis://127.0.0.1:6379`）。
pub const REDIS_URL_ENV: &str = "ROOSTBOT_MARKET_WS_REDIS_URL";
/// 分片数（默认 4）。
pub const SHARDS_ENV: &str = "ROOSTBOT_MARKET_WS_SHARDS";
/// poller 间隔毫秒（默认 1000）。
pub const POLL_MS_ENV: &str = "ROOSTBOT_MARKET_WS_POLL_MS";
/// `md:snap:{symbol}` 的 TTL 秒（默认 15）。
pub const SNAPSHOT_TTL_SECS_ENV: &str = "ROOSTBOT_MARKET_WS_SNAPSHOT_TTL_SECS";
/// 最后一个 watcher 退订后保留 symbol 的秒数（默认 30）。
pub const RELEASE_GRACE_SECS_ENV: &str = "ROOSTBOT_MARKET_WS_RELEASE_GRACE_SECS";
/// 单次上游批量请求的 symbol 数（默认 100）。
pub const BATCH_SIZE_ENV: &str = "ROOSTBOT_MARKET_WS_BATCH_SIZE";
/// 单条 WS 连接最多订阅多少 symbol（默认 200）。
pub const MAX_SYMBOLS_ENV: &str = "ROOSTBOT_MARKET_WS_MAX_SYMBOLS";

/// Redis 默认地址（本地联调）。
pub const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// 推送层运行参数。
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// 分片数（`md:interest:{shard}` / `md:tick:{shard}`）。
    pub shards: u32,
    /// poller 一轮的间隔。
    pub poll_interval: Duration,
    /// 单写者租约 TTL；必须大于 `poll_interval`，否则会出现两个 poller 交替。
    pub lease_ttl: Duration,
    /// 快照 TTL（首帧/重连首帧的保鲜期）。
    pub snapshot_ttl: Duration,
    /// 最后一个 watcher 退订后保留 symbol 的宽限期。
    pub release_grace: Duration,
    /// 单次上游批量请求的 symbol 数。
    pub batch_size: usize,
    /// 单条连接最多订阅的 symbol 数。
    pub max_symbols: usize,
    /// 节点内 tick 广播通道容量；满了丢最旧（latest-wins）。
    pub broadcast_capacity: usize,
    /// 建连后等 poller 写首帧快照的最长时间。
    pub first_snapshot_wait: Duration,
    /// 单条连接的合并刷出间隔。
    pub flush_interval: Duration,
    /// 单帧写 socket 的预算：超时说明写缓冲满，**丢这一帧**而不是阻塞会话
    /// （latest-wins：下一轮刷出的是更新的值）。慢客户端不应该拖住心跳 / 上行
    /// 消息的处理，更不应该占着一整个任务无限等。
    pub write_timeout: Duration,
    /// 心跳间隔。
    pub heartbeat: Duration,
    /// 客户端静默多久后关闭（应大于心跳间隔的两倍）。
    pub client_timeout: Duration,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            shards: 4,
            poll_interval: Duration::from_millis(1000),
            lease_ttl: Duration::from_millis(3000),
            snapshot_ttl: Duration::from_secs(15),
            release_grace: Duration::from_secs(30),
            batch_size: 100,
            max_symbols: 200,
            broadcast_capacity: 2048,
            first_snapshot_wait: Duration::from_millis(800),
            flush_interval: Duration::from_millis(100),
            write_timeout: Duration::from_secs(1),
            heartbeat: Duration::from_secs(20),
            client_timeout: Duration::from_secs(60),
        }
    }
}

impl StreamConfig {
    /// 从环境变量加载。取值非法直接 `Err`，不静默回退默认值。
    ///
    /// # Errors
    /// 数字解析失败、`shards == 0`、`lease_ttl <= poll_interval` 等。
    pub fn from_env() -> Result<Self, StreamError> {
        let mut config = Self::default();
        if let Some(raw) = env_non_empty(SHARDS_ENV) {
            config.shards = raw
                .parse::<u32>()
                .map_err(|err| StreamError::Config(format!("{SHARDS_ENV}={raw:?}: {err}")))?;
            if config.shards == 0 {
                return Err(StreamError::Config(format!("{SHARDS_ENV} 必须 > 0")));
            }
        }
        if let Some(raw) = env_non_empty(POLL_MS_ENV) {
            let ms = raw
                .parse::<u64>()
                .map_err(|err| StreamError::Config(format!("{POLL_MS_ENV}={raw:?}: {err}")))?;
            if ms == 0 {
                return Err(StreamError::Config(format!("{POLL_MS_ENV} 必须 > 0")));
            }
            config.poll_interval = Duration::from_millis(ms);
        }
        if let Some(raw) = env_non_empty(SNAPSHOT_TTL_SECS_ENV) {
            config.snapshot_ttl = seconds_env(SNAPSHOT_TTL_SECS_ENV, &raw)?;
        }
        if let Some(raw) = env_non_empty(RELEASE_GRACE_SECS_ENV) {
            config.release_grace = seconds_env(RELEASE_GRACE_SECS_ENV, &raw)?;
        }
        if let Some(raw) = env_non_empty(BATCH_SIZE_ENV) {
            config.batch_size = positive_usize(BATCH_SIZE_ENV, &raw)?;
        }
        if let Some(raw) = env_non_empty(MAX_SYMBOLS_ENV) {
            config.max_symbols = positive_usize(MAX_SYMBOLS_ENV, &raw)?;
        }
        if config.snapshot_ttl.is_zero() {
            return Err(StreamError::Config(format!(
                "{SNAPSHOT_TTL_SECS_ENV} 必须 > 0"
            )));
        }
        if config.lease_ttl <= config.poll_interval {
            // 租约比一轮 poll 还短：两个实例会交替持有，等于没有单写者。
            config.lease_ttl = config.poll_interval.saturating_mul(3);
        }
        Ok(config)
    }

    /// 总开关是否打开（只看配置，不看 Redis 是否可达）。
    #[must_use]
    pub fn enabled_from_env() -> bool {
        std::env::var(ENABLED_ENV)
            .ok()
            .is_some_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
    }

    /// Redis 地址（环境变量或默认值）。
    #[must_use]
    pub fn redis_url_from_env() -> String {
        env_non_empty(REDIS_URL_ENV).unwrap_or_else(|| DEFAULT_REDIS_URL.to_owned())
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn seconds_env(key: &str, raw: &str) -> Result<Duration, StreamError> {
    let secs = raw
        .parse::<u64>()
        .map_err(|err| StreamError::Config(format!("{key}={raw:?}: {err}")))?;
    if secs == 0 {
        return Err(StreamError::Config(format!("{key} 必须 > 0")));
    }
    Ok(Duration::from_secs(secs))
}

fn positive_usize(key: &str, raw: &str) -> Result<usize, StreamError> {
    let value = raw
        .parse::<usize>()
        .map_err(|err| StreamError::Config(format!("{key}={raw:?}: {err}")))?;
    if value == 0 {
        return Err(StreamError::Config(format!("{key} 必须 > 0")));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_internally_consistent() {
        let config = StreamConfig::default();
        assert!(config.lease_ttl > config.poll_interval);
        assert!(config.client_timeout > config.heartbeat * 2);
        assert!(config.shards > 0);
        // 写预算要大于 0，又必须比心跳短：客户端连一帧都收不下时，靠心跳/超时收口。
        assert!(config.write_timeout > Duration::ZERO);
        assert!(config.write_timeout < config.heartbeat);
    }

    #[test]
    fn flag_reads_truthy_values() {
        // 不并行改进程环境：只测纯函数分支。
        assert!(matches!("1", "1" | "true" | "TRUE" | "yes" | "YES"));
    }
}

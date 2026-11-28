//! Redis 后端：兴趣计数 / 快照 / Pub/Sub tick / 单写者租约 / 序号。
//!
//! 键布局（`docs/design/market-streaming.md` 有完整说明）：
//!
//! ```text
//! md:interest:{shard}   Hash   symbol → watcher 数（0 = 宽限期）
//! md:released:{shard}   ZSet   symbol → 宽限期截止（Unix ms）
//! md:snap:{symbol}      String 首帧快照 JSON（PX snapshot_ttl）
//! md:tick:{shard}       Pub/Sub 频道，tick JSON
//! md:poller:lease:{shard} String 单写者租约（PX lease_ttl，值 = owner）
//! md:seq:{shard}        String tick 序号（INCRBY）
//! ```
//!
//! ## 为什么 tick 用 Pub/Sub 而不是 Streams
//!
//! tick 是**可丢的最新值**：断线重连先拿 `md:snap` 首帧，之后只要最新价。
//! Streams 的回放能力在这里没有消费者（没人要"漏掉的那 3 秒"），却要额外
//! 维护保留期 / 清理，所以 v1 用 Pub/Sub。心跳与重连补首帧见设计文档。
//!
//! 发布失败**不重试**：下一轮 poll 会重新发一条更新的值，latest-wins 本来
//! 就会覆盖它。

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use redis::aio::ConnectionManager;
use tokio::sync::broadcast;

use super::{InterestEntry, StreamBackend};
use crate::config::StreamConfig;
use crate::error::StreamError;
use crate::shard::shard_of;
use crate::tick::{MarketSnapshot, Tick};

const INTEREST_KEY: &str = "md:interest";
const RELEASED_KEY: &str = "md:released";
const SNAPSHOT_KEY: &str = "md:snap";
const TICK_CHANNEL: &str = "md:tick";
const LEASE_KEY: &str = "md:poller:lease";
const SEQ_KEY: &str = "md:seq";

/// 一次连接 Redis 的超时：Redis 不在就快速降级，不拖住进程启动。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

const ADD_SCRIPT: &str = r"
local v = redis.call('HINCRBY', KEYS[1], ARGV[1], 1)
if v > 0 then
  redis.call('ZREM', KEYS[2], ARGV[1])
end
return v
";

const REMOVE_SCRIPT: &str = r"
local v = redis.call('HINCRBY', KEYS[1], ARGV[1], -1)
if v <= 0 then
  redis.call('HSET', KEYS[1], ARGV[1], 0)
  redis.call('ZADD', KEYS[2], ARGV[2], ARGV[1])
  return 0
end
return v
";

const SWEEP_SCRIPT: &str = r"
local due = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', ARGV[1], 'LIMIT', 0, 200)
local removed = {}
for _, sym in ipairs(due) do
  local count = tonumber(redis.call('HGET', KEYS[1], sym) or '0')
  if count <= 0 then
    redis.call('HDEL', KEYS[1], sym)
    table.insert(removed, sym)
  end
  redis.call('ZREM', KEYS[2], sym)
end
return removed
";

const LEASE_SCRIPT: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('PEXPIRE', KEYS[1], ARGV[2])
end
local ok = redis.call('SET', KEYS[1], ARGV[1], 'NX', 'PX', ARGV[2])
if ok then
  return 1
end
return 0
";

const RELEASE_SCRIPT: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
";

/// Redis 后端。连接是 multiplexed [`ConnectionManager`]；Pub/Sub 用一条独立
/// 连接（后台任务），断线后自动重连并重新订阅。
pub struct RedisBackend {
    manager: ConnectionManager,
    ticks: broadcast::Sender<Tick>,
    shards: u32,
    snapshot_ttl: Duration,
    release_grace: Duration,
    lease_ttl: Duration,
}

impl std::fmt::Debug for RedisBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RedisBackend")
            .field("shards", &self.shards)
            .field("snapshot_ttl", &self.snapshot_ttl)
            .finish_non_exhaustive()
    }
}

impl RedisBackend {
    /// 连接 Redis 并启动 Pub/Sub 接收任务。
    ///
    /// # Errors
    /// URL 非法、连接 / PING 超时、Pub/Sub 订阅失败。
    pub async fn connect(url: &str, config: &StreamConfig) -> Result<Self, StreamError> {
        let client = redis::Client::open(url)?;
        let mut manager = tokio::time::timeout(CONNECT_TIMEOUT, client.get_connection_manager())
            .await
            .map_err(|_| {
                StreamError::Unavailable(format!("连接 Redis 超时（{CONNECT_TIMEOUT:?}）"))
            })??;
        let pong: String = tokio::time::timeout(
            CONNECT_TIMEOUT,
            redis::cmd("PING").query_async(&mut manager),
        )
        .await
        .map_err(|_| StreamError::Unavailable("Redis PING 超时".to_owned()))??;
        if pong != "PONG" {
            return Err(StreamError::Unavailable(format!(
                "Redis PING 返回 {pong:?}（期望 PONG）"
            )));
        }

        let (ticks, _) = broadcast::channel(config.broadcast_capacity.max(1));
        let pump_client = client.clone();
        let pump_ticks = ticks.clone();
        tokio::spawn(async move {
            // 断线后一直重试：HTTP 行情不依赖它，但推送该自己回来。
            loop {
                match pump_pubsub(&pump_client, &pump_ticks).await {
                    Ok(()) => tracing::warn!("行情 tick Pub/Sub 流结束，1s 后重连"),
                    Err(err) => tracing::warn!(error = %err, "行情 tick Pub/Sub 失败，1s 后重连"),
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });

        Ok(Self {
            manager,
            ticks,
            shards: config.shards.max(1),
            snapshot_ttl: config.snapshot_ttl,
            release_grace: config.release_grace,
            lease_ttl: config.lease_ttl,
        })
    }

    /// 当前连接是否还活着（`PING`）。给 `/ws/v1/market-data/status` 与测试用。
    ///
    /// # Errors
    /// Redis 不可达。
    pub async fn ping(&self) -> Result<(), StreamError> {
        let mut manager = self.manager.clone();
        let pong: String = redis::cmd("PING").query_async(&mut manager).await?;
        if pong == "PONG" {
            Ok(())
        } else {
            Err(StreamError::Unavailable(format!("PING 返回 {pong:?}")))
        }
    }

    fn connection(&self) -> ConnectionManager {
        self.manager.clone()
    }
}

#[async_trait]
impl StreamBackend for RedisBackend {
    async fn interest_add(&self, symbol: &str) -> Result<i64, StreamError> {
        let mut connection = self.connection();
        let count = redis::Script::new(ADD_SCRIPT)
            .key(interest_key(shard_of(symbol, self.shards)))
            .key(released_key(shard_of(symbol, self.shards)))
            .arg(symbol)
            .invoke_async(&mut connection)
            .await?;
        Ok(count)
    }

    async fn interest_remove(&self, symbol: &str) -> Result<i64, StreamError> {
        let shard = shard_of(symbol, self.shards);
        let deadline = wall_ms(self.release_grace);
        let mut connection = self.connection();
        let count = redis::Script::new(REMOVE_SCRIPT)
            .key(interest_key(shard))
            .key(released_key(shard))
            .arg(symbol)
            .arg(deadline)
            .invoke_async(&mut connection)
            .await?;
        Ok(count)
    }

    async fn interest_symbols(&self, shard: u32) -> Result<Vec<InterestEntry>, StreamError> {
        let mut connection = self.connection();
        let raw: Vec<(String, i64)> = redis::cmd("HGETALL")
            .arg(interest_key(shard))
            .query_async(&mut connection)
            .await?;
        let mut entries: Vec<InterestEntry> = raw
            .into_iter()
            .map(|(symbol, watchers)| InterestEntry { symbol, watchers })
            .collect();
        entries.sort_by(|left, right| left.symbol.cmp(&right.symbol));
        Ok(entries)
    }

    async fn sweep_released(&self, shard: u32, now: Instant) -> Result<Vec<String>, StreamError> {
        let delta = now.saturating_duration_since(Instant::now());
        let deadline = wall_ms(delta);
        let mut connection = self.connection();
        let removed: Vec<String> = redis::Script::new(SWEEP_SCRIPT)
            .key(interest_key(shard))
            .key(released_key(shard))
            .arg(deadline)
            .invoke_async(&mut connection)
            .await?;
        Ok(removed)
    }

    async fn snapshot_get(&self, symbol: &str) -> Result<Option<MarketSnapshot>, StreamError> {
        let mut connection = self.connection();
        let raw: Option<String> = redis::cmd("GET")
            .arg(snapshot_key(symbol))
            .query_async(&mut connection)
            .await?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        match serde_json::from_str::<MarketSnapshot>(&raw) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(err) => {
                tracing::warn!(symbol, error = %err, "md:snap 内容不是合法快照，按缺失处理");
                Ok(None)
            }
        }
    }

    async fn snapshot_put(&self, snapshot: &MarketSnapshot) -> Result<(), StreamError> {
        let payload = serde_json::to_string(snapshot)
            .map_err(|err| StreamError::Parse(format!("快照序列化失败: {err}")))?;
        let ttl_ms = i64::try_from(self.snapshot_ttl.as_millis()).unwrap_or(i64::MAX);
        let mut connection = self.connection();
        let _: () = redis::cmd("SET")
            .arg(snapshot_key(&snapshot.symbol))
            .arg(payload)
            .arg("PX")
            .arg(ttl_ms)
            .query_async(&mut connection)
            .await?;
        Ok(())
    }

    async fn publish(&self, tick: &Tick) -> Result<(), StreamError> {
        let payload = serde_json::to_string(tick)
            .map_err(|err| StreamError::Parse(format!("tick 序列化失败: {err}")))?;
        let mut connection = self.connection();
        let _: i64 = redis::cmd("PUBLISH")
            .arg(tick_channel(shard_of(&tick.symbol, self.shards)))
            .arg(payload)
            .query_async(&mut connection)
            .await?;
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<Tick> {
        self.ticks.subscribe()
    }

    async fn next_seq(&self, shard: u32, count: u64) -> Result<u64, StreamError> {
        let mut connection = self.connection();
        if count == 0 {
            let current: Option<u64> = redis::cmd("GET")
                .arg(seq_key(shard))
                .query_async(&mut connection)
                .await?;
            return Ok(current.unwrap_or(0));
        }
        let last: u64 = redis::cmd("INCRBY")
            .arg(seq_key(shard))
            .arg(count)
            .query_async(&mut connection)
            .await?;
        // INCRBY 返回加完后的值；这 count 个序号是 [last-count+1, last]。
        Ok(last.saturating_sub(count).saturating_add(1))
    }

    async fn refresh_lease(&self, shard: u32, owner: &str) -> Result<bool, StreamError> {
        let ttl_ms = i64::try_from(self.lease_ttl.as_millis()).unwrap_or(i64::MAX);
        let mut connection = self.connection();
        let owned: i64 = redis::Script::new(LEASE_SCRIPT)
            .key(lease_key(shard))
            .arg(owner)
            .arg(ttl_ms)
            .invoke_async(&mut connection)
            .await?;
        Ok(owned == 1)
    }

    async fn release_lease(&self, shard: u32, owner: &str) -> Result<(), StreamError> {
        let mut connection = self.connection();
        let _: i64 = redis::Script::new(RELEASE_SCRIPT)
            .key(lease_key(shard))
            .arg(owner)
            .invoke_async(&mut connection)
            .await?;
        Ok(())
    }
}

/// 后台 Pub/Sub 接收循环：订阅 `md:tick:*`，把 payload 解成 [`Tick`] 后写进
/// 节点内广播通道。返回 `Ok(())` 表示流正常结束（Redis 断开），调用方重连。
async fn pump_pubsub(
    client: &redis::Client,
    ticks: &broadcast::Sender<Tick>,
) -> Result<(), StreamError> {
    let mut pubsub = client.get_async_pubsub().await?;
    pubsub.psubscribe(format!("{TICK_CHANNEL}:*")).await?;
    let mut stream = pubsub.on_message();
    while let Some(message) = stream.next().await {
        let payload = match message.get_payload::<String>() {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(error = %err, "tick Pub/Sub payload 解码失败");
                continue;
            }
        };
        match serde_json::from_str::<Tick>(&payload) {
            Ok(tick) => {
                // 没有订阅者不算错；通道满时丢最旧，latest-wins。
                let _ = ticks.send(tick);
            }
            Err(err) => tracing::warn!(error = %err, "tick Pub/Sub payload 不是合法 tick"),
        }
    }
    Ok(())
}

fn interest_key(shard: u32) -> String {
    format!("{INTEREST_KEY}:{shard}")
}

fn released_key(shard: u32) -> String {
    format!("{RELEASED_KEY}:{shard}")
}

fn snapshot_key(symbol: &str) -> String {
    format!("{SNAPSHOT_KEY}:{symbol}")
}

fn tick_channel(shard: u32) -> String {
    format!("{TICK_CHANNEL}:{shard}")
}

fn lease_key(shard: u32) -> String {
    format!("{LEASE_KEY}:{shard}")
}

fn seq_key(shard: u32) -> String {
    format!("{SEQ_KEY}:{shard}")
}

/// 从现在起 `after` 之后的 Unix 毫秒：把本地 `Instant` 宽限期翻译成 Redis
/// 侧的绝对时间（多实例之间只有墙上时钟可比）。
fn wall_ms(after: Duration) -> i64 {
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    base.saturating_add(i64::try_from(after.as_millis()).unwrap_or(i64::MAX))
}

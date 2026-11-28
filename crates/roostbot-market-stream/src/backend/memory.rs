//! 内存后端：单测、离线演示用；语义与 Redis 后端逐条对齐。
//!
//! 不依赖 tokio 的时钟：宽限期用 `Instant` 记录，`sweep_released` 的 `now`
//! 由调用方传，所以"30s 后清理"可以在微秒内测完。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::broadcast;

use super::{InterestEntry, StreamBackend};
use crate::config::StreamConfig;
use crate::error::StreamError;
use crate::shard::shard_of;
use crate::tick::{MarketSnapshot, Tick};

/// 一个进程内的推送层后端。
#[derive(Debug)]
pub struct MemoryBackend {
    shards: u32,
    snapshot_ttl: Duration,
    release_grace: Duration,
    lease_ttl: Duration,
    inner: Mutex<MemoryState>,
    ticks: broadcast::Sender<Tick>,
    seq: Vec<AtomicU64>,
}

#[derive(Debug, Default)]
struct MemoryState {
    /// symbol → watcher 数（0 = 宽限期）。
    interest: HashMap<String, i64>,
    /// symbol → 宽限期截止时刻。
    released: HashMap<String, Instant>,
    /// symbol → (快照, 过期时刻)。
    snapshots: HashMap<String, (MarketSnapshot, Instant)>,
    /// shard → (owner, 租约到期时刻)。
    leases: HashMap<u32, (String, Instant)>,
}

impl MemoryBackend {
    /// 按配置构造；`broadcast_capacity` 决定节点内 tick 通道容量。
    #[must_use]
    pub fn new(config: &StreamConfig) -> Self {
        let (ticks, _) = broadcast::channel(config.broadcast_capacity.max(1));
        Self {
            shards: config.shards.max(1),
            snapshot_ttl: config.snapshot_ttl,
            release_grace: config.release_grace,
            lease_ttl: config.lease_ttl,
            inner: Mutex::new(MemoryState::default()),
            ticks,
            seq: (0..config.shards.max(1))
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.inner.lock().expect("内存推送后端的元数据锁未被毒化")
    }
}

#[async_trait]
impl StreamBackend for MemoryBackend {
    async fn interest_add(&self, symbol: &str) -> Result<i64, StreamError> {
        let mut state = self.state();
        let count = {
            let entry = state.interest.entry(symbol.to_owned()).or_insert(0);
            *entry += 1;
            *entry
        };
        // 有人重新订阅：撤销宽限期。
        state.released.remove(symbol);
        Ok(count)
    }

    async fn interest_remove(&self, symbol: &str) -> Result<i64, StreamError> {
        let mut state = self.state();
        let count = state.interest.entry(symbol.to_owned()).or_insert(0);
        *count = (*count - 1).max(0);
        if *count == 0 {
            // 不删字段：宽限期内继续轮询，让"切 symbol 再切回来"不闪空。
            state
                .released
                .insert(symbol.to_owned(), Instant::now() + self.release_grace);
            return Ok(0);
        }
        Ok(*count)
    }

    async fn interest_symbols(&self, shard: u32) -> Result<Vec<InterestEntry>, StreamError> {
        let state = self.state();
        let mut entries: Vec<InterestEntry> = state
            .interest
            .iter()
            .filter(|(symbol, _)| shard_of(symbol, self.shards) == shard)
            .map(|(symbol, watchers)| InterestEntry {
                symbol: symbol.clone(),
                watchers: *watchers,
            })
            .collect();
        entries.sort_by(|left, right| left.symbol.cmp(&right.symbol));
        Ok(entries)
    }

    async fn sweep_released(&self, shard: u32, now: Instant) -> Result<Vec<String>, StreamError> {
        let mut state = self.state();
        let due: Vec<String> = state
            .released
            .iter()
            .filter(|(symbol, deadline)| {
                **deadline <= now && shard_of(symbol, self.shards) == shard
            })
            .map(|(symbol, _)| symbol.clone())
            .collect();
        for symbol in &due {
            state.released.remove(symbol);
            if state.interest.get(symbol).copied().unwrap_or(0) <= 0 {
                state.interest.remove(symbol);
            }
        }
        Ok(due)
    }

    async fn snapshot_get(&self, symbol: &str) -> Result<Option<MarketSnapshot>, StreamError> {
        let state = self.state();
        Ok(state
            .snapshots
            .get(symbol)
            .filter(|(_, expires)| *expires > Instant::now())
            .map(|(snapshot, _)| snapshot.clone()))
    }

    async fn snapshot_put(&self, snapshot: &MarketSnapshot) -> Result<(), StreamError> {
        let mut state = self.state();
        state.snapshots.insert(
            snapshot.symbol.clone(),
            (snapshot.clone(), Instant::now() + self.snapshot_ttl),
        );
        Ok(())
    }

    async fn publish(&self, tick: &Tick) -> Result<(), StreamError> {
        // 没有订阅者不是错误：poller 不知道谁在看。
        let _ = self.ticks.send(tick.clone());
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<Tick> {
        self.ticks.subscribe()
    }

    async fn next_seq(&self, shard: u32, count: u64) -> Result<u64, StreamError> {
        let counter = self
            .seq
            .get(shard as usize)
            .ok_or_else(|| StreamError::Unavailable(format!("shard {shard} 越界")))?;
        if count == 0 {
            return Ok(counter.load(Ordering::SeqCst));
        }
        let last = counter.fetch_add(count, Ordering::SeqCst) + count;
        Ok(last - count + 1)
    }

    async fn refresh_lease(&self, shard: u32, owner: &str) -> Result<bool, StreamError> {
        let mut state = self.state();
        let now = Instant::now();
        match state.leases.get(&shard) {
            Some((current, expires)) if current == owner && *expires > now => {
                state
                    .leases
                    .insert(shard, (owner.to_owned(), now + self.lease_ttl));
                Ok(true)
            }
            Some((_, expires)) if *expires > now => Ok(false),
            _ => {
                state
                    .leases
                    .insert(shard, (owner.to_owned(), now + self.lease_ttl));
                Ok(true)
            }
        }
    }

    async fn release_lease(&self, shard: u32, owner: &str) -> Result<(), StreamError> {
        let mut state = self.state();
        if state
            .leases
            .get(&shard)
            .is_some_and(|(current, _)| current == owner)
        {
            state.leases.remove(&shard);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn backend() -> MemoryBackend {
        MemoryBackend::new(&StreamConfig {
            shards: 1,
            ..StreamConfig::default()
        })
    }

    fn snapshot(symbol: &str, price: f64) -> MarketSnapshot {
        MarketSnapshot {
            symbol: symbol.to_owned(),
            market: "us".to_owned(),
            price: Some(price),
            ..MarketSnapshot::default()
        }
    }

    #[tokio::test]
    async fn interest_counts_and_releases_after_grace_only() {
        let backend = backend();
        assert_eq!(backend.interest_add("AAPL").await.unwrap(), 1);
        assert_eq!(backend.interest_add("AAPL").await.unwrap(), 2);
        assert_eq!(backend.interest_remove("AAPL").await.unwrap(), 1);
        // 非最后一个 watcher：不登记宽限期。
        assert!(
            backend
                .sweep_released(0, Instant::now() + Duration::from_secs(31))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(backend.interest_remove("AAPL").await.unwrap(), 0);
        // 宽限期内不清。
        assert!(
            backend
                .sweep_released(0, Instant::now() + Duration::from_secs(10))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(backend.interest_symbols(0).await.unwrap().len(), 1);
        // 30s 后清。
        let removed = backend
            .sweep_released(0, Instant::now() + Duration::from_secs(31))
            .await
            .unwrap();
        assert_eq!(removed, vec!["AAPL".to_owned()]);
        assert!(backend.interest_symbols(0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn re_subscribe_cancels_pending_release() {
        let backend = backend();
        backend.interest_add("AAPL").await.unwrap();
        backend.interest_remove("AAPL").await.unwrap();
        backend.interest_add("AAPL").await.unwrap();
        let removed = backend
            .sweep_released(0, Instant::now() + Duration::from_secs(31))
            .await
            .unwrap();
        assert!(removed.is_empty(), "重新订阅后不应被清理");
        assert_eq!(backend.interest_symbols(0).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn snapshots_expire_and_are_scoped_to_the_symbol() {
        let backend = MemoryBackend::new(&StreamConfig {
            snapshot_ttl: Duration::from_millis(20),
            ..StreamConfig::default()
        });
        backend.snapshot_put(&snapshot("AAPL", 1.0)).await.unwrap();
        assert!(backend.snapshot_get("AAPL").await.unwrap().is_some());
        assert!(backend.snapshot_get("MSFT").await.unwrap().is_none());
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(backend.snapshot_get("AAPL").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn leases_are_exclusive_and_renew_only_for_the_owner() {
        let backend = backend();
        assert!(backend.refresh_lease(0, "a").await.unwrap());
        assert!(!backend.refresh_lease(0, "b").await.unwrap());
        assert!(backend.refresh_lease(0, "a").await.unwrap());
        backend.release_lease(0, "a").await.unwrap();
        assert!(backend.refresh_lease(0, "b").await.unwrap());
    }

    #[tokio::test]
    async fn seq_is_monotonic_per_shard() {
        let backend = backend();
        assert_eq!(backend.next_seq(0, 3).await.unwrap(), 1);
        assert_eq!(backend.next_seq(0, 2).await.unwrap(), 4);
        assert_eq!(backend.next_seq(0, 0).await.unwrap(), 5);
    }
}

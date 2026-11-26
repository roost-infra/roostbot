//! 行情代理层存储的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现一致：
//! - `put` 覆盖同一个 `key`（对应 `on conflict … do update`）；
//! - 过期条目**不删除**（调用方需要它做 stale 回退）；
//! - 健康度是进程内状态，重启即清零（与 PG 实现相同，因为健康度不落库）。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{
    MarketCacheEntry, MarketHealth, MarketStore, MarketStoreError, UpstreamFailure, apply_failure,
    apply_success,
};

#[derive(Debug, Default)]
pub struct MemoryMarketStore {
    cache: Mutex<HashMap<String, MarketCacheEntry>>,
    health: Mutex<MarketHealth>,
}

impl MemoryMarketStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl MarketStore for MemoryMarketStore {
    async fn get(&self, key: &str) -> Result<Option<MarketCacheEntry>, MarketStoreError> {
        Ok(self
            .cache
            .lock()
            .expect("行情缓存锁未被毒化")
            .get(key)
            .cloned())
    }

    async fn put(&self, entry: MarketCacheEntry) -> Result<(), MarketStoreError> {
        self.cache
            .lock()
            .expect("行情缓存锁未被毒化")
            .insert(entry.key.clone(), entry);
        Ok(())
    }

    async fn upstream_health(&self) -> Result<MarketHealth, MarketStoreError> {
        Ok(self.health.lock().expect("上游健康度锁未被毒化").clone())
    }

    async fn record_success(
        &self,
        status: u16,
        at: DateTime<Utc>,
    ) -> Result<MarketHealth, MarketStoreError> {
        let mut health = self.health.lock().expect("上游健康度锁未被毒化");
        apply_success(&mut health, status, at);
        Ok(health.clone())
    }

    async fn record_failure(
        &self,
        failure: UpstreamFailure,
    ) -> Result<MarketHealth, MarketStoreError> {
        let mut health = self.health.lock().expect("上游健康度锁未被毒化");
        apply_failure(&mut health, &failure);
        Ok(health.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::UpstreamState;
    use chrono::TimeZone;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).single().unwrap()
    }

    fn entry(key: &str, expires_at: DateTime<Utc>) -> MarketCacheEntry {
        MarketCacheEntry {
            key: key.to_owned(),
            payload: serde_json::json!({ "ok": true }),
            as_of: at(10),
            expires_at,
        }
    }

    #[tokio::test]
    async fn put_overwrites_and_expired_entries_remain_readable() {
        let store = MemoryMarketStore::new();
        store.put(entry("k", at(100))).await.unwrap();
        store.put(entry("k", at(200))).await.unwrap();
        let cached = store.get("k").await.unwrap().expect("缓存存在");
        assert_eq!(cached.expires_at, at(200), "同一 key 只保留最新响应");

        // 过期条目仍可读：调用方要靠它做 stale 回退。
        assert!(store.get("k").await.unwrap().unwrap().expires_at < at(300));
        assert!(store.get("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn health_tracks_consecutive_failures() {
        let store = MemoryMarketStore::new();
        assert_eq!(
            store.upstream_health().await.unwrap().upstream,
            UpstreamState::Ok
        );
        let failure = UpstreamFailure {
            status: Some(503),
            error: "upstream 503".to_owned(),
            retry_after_secs: None,
            at: at(1),
        };
        for expected_failures in 1..=3 {
            let health = store.record_failure(failure.clone()).await.unwrap();
            assert_eq!(health.consecutive_failures, expected_failures);
        }
        assert_eq!(
            store.upstream_health().await.unwrap().upstream,
            UpstreamState::Down
        );

        let health = store.record_success(200, at(2)).await.unwrap();
        assert_eq!(health.upstream, UpstreamState::Ok);
        assert_eq!(health.consecutive_failures, 0);
    }
}

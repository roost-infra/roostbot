//! 行情代理层存储的 Postgres 实现：缓存落库，健康度留在进程内。
//!
//! 健康度不落库是有意的：它是"本实例最近看到的上游"，不是全局事实；
//! 跨实例共享会让一台机器把另一台机器遇到的 429 当成自己的退避窗口。

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_db::{MarketCacheRow, MarketRepo};
use sqlx::PgPool;

use super::{
    MarketCacheEntry, MarketHealth, MarketStore, MarketStoreError, UpstreamFailure, apply_failure,
    apply_success,
};

#[derive(Debug)]
pub struct PgMarketStore {
    pool: PgPool,
    health: Mutex<MarketHealth>,
}

impl PgMarketStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            health: Mutex::new(MarketHealth::default()),
        }
    }
}

fn db_error(err: &sqlx::Error) -> MarketStoreError {
    MarketStoreError::Unavailable(err.to_string())
}

#[async_trait]
impl MarketStore for PgMarketStore {
    async fn get(&self, key: &str) -> Result<Option<MarketCacheEntry>, MarketStoreError> {
        MarketRepo::get(&self.pool, key)
            .await
            .map_err(|err| db_error(&err))
            .map(|row| {
                row.map(
                    |MarketCacheRow {
                         key,
                         payload,
                         as_of,
                         expires_at,
                     }| MarketCacheEntry {
                        key,
                        payload,
                        as_of,
                        expires_at,
                    },
                )
            })
    }

    async fn put(&self, entry: MarketCacheEntry) -> Result<(), MarketStoreError> {
        MarketRepo::put(
            &self.pool,
            &MarketCacheRow {
                key: entry.key,
                payload: entry.payload,
                as_of: entry.as_of,
                expires_at: entry.expires_at,
            },
        )
        .await
        .map_err(|err| db_error(&err))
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

//! 行情代理层存储的 Postgres 实现：缓存 + A 股历史落库，健康度留在进程内。
//!
//! 健康度不落库是有意的：它是"本实例最近看到的上游"，不是全局事实；
//! 跨实例共享会让一台机器把另一台机器遇到的 429 当成自己的退避窗口。
//!
//! A 股池子 / 情绪历史（迁移 `0049_market_limit_pools.sql`）**是事实**：
//! push2ex 只给当天，历史只能来自这里。池子写入整组替换、情绪 upsert，
//! SQL 与并发规则见 [`MarketRepo`]。

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use roostbot_db::{LimitPoolDbRow, MarketCacheRow, MarketRepo, SentimentDbRow};
use sqlx::PgPool;

use super::{
    LimitPoolRow, MarketCacheEntry, MarketHealth, MarketStore, MarketStoreError, SentimentRow,
    UpstreamFailure, apply_failure, apply_success,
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

    async fn replace_limit_pool_rows(&self, rows: &[LimitPoolRow]) -> Result<(), MarketStoreError> {
        let db_rows: Vec<LimitPoolDbRow> = rows.iter().map(to_db_limit_pool_row).collect();
        MarketRepo::replace_limit_pool_rows(&self.pool, &db_rows)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn limit_pool_rows(
        &self,
        kind: &str,
        date: NaiveDate,
    ) -> Result<Vec<LimitPoolRow>, MarketStoreError> {
        MarketRepo::limit_pool_rows(&self.pool, kind, date)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(from_db_limit_pool_row).collect())
    }

    async fn upsert_sentiment_row(&self, row: &SentimentRow) -> Result<(), MarketStoreError> {
        MarketRepo::upsert_sentiment_row(&self.pool, &to_db_sentiment_row(row))
            .await
            .map_err(|err| db_error(&err))
    }

    async fn sentiment_row_history(
        &self,
        limit: usize,
    ) -> Result<Vec<SentimentRow>, MarketStoreError> {
        MarketRepo::sentiment_row_history(&self.pool, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(from_db_sentiment_row).collect())
    }
}

// ---------------------------------------------------------------- 行类型翻译
//
// 存储层行类型（roostbot-store）与仓储行类型（roostbot-db）字段一一对应；
// 分开定义是为了 store 不反向依赖 db 的 `FromRow` 细节。

fn to_db_limit_pool_row(row: &LimitPoolRow) -> LimitPoolDbRow {
    LimitPoolDbRow {
        pool_date: row.pool_date,
        kind: row.kind.clone(),
        symbol: row.symbol.clone(),
        name: row.name.clone(),
        market: row.market,
        price: row.price,
        change_pct: row.change_pct,
        amount: row.amount,
        turnover_rate: row.turnover_rate,
        float_market_cap: row.float_market_cap,
        total_market_cap: row.total_market_cap,
        boards: row.boards,
        first_seal_time: row.first_seal_time.clone(),
        last_seal_time: row.last_seal_time.clone(),
        seal_amount: row.seal_amount,
        broken_times: row.broken_times,
        limit_price: row.limit_price,
        amplitude: row.amplitude,
        pe_ratio: row.pe_ratio,
        industry: row.industry.clone(),
        limit_stat: row.limit_stat.clone(),
        captured_at: row.captured_at,
    }
}

fn from_db_limit_pool_row(row: LimitPoolDbRow) -> LimitPoolRow {
    LimitPoolRow {
        pool_date: row.pool_date,
        kind: row.kind,
        symbol: row.symbol,
        name: row.name,
        market: row.market,
        price: row.price,
        change_pct: row.change_pct,
        amount: row.amount,
        turnover_rate: row.turnover_rate,
        float_market_cap: row.float_market_cap,
        total_market_cap: row.total_market_cap,
        boards: row.boards,
        first_seal_time: row.first_seal_time,
        last_seal_time: row.last_seal_time,
        seal_amount: row.seal_amount,
        broken_times: row.broken_times,
        limit_price: row.limit_price,
        amplitude: row.amplitude,
        pe_ratio: row.pe_ratio,
        industry: row.industry,
        limit_stat: row.limit_stat,
        captured_at: row.captured_at,
    }
}

fn to_db_sentiment_row(row: &SentimentRow) -> SentimentDbRow {
    SentimentDbRow {
        pool_date: row.pool_date,
        limit_up_count: row.limit_up_count,
        limit_down_count: row.limit_down_count,
        broken_count: row.broken_count,
        touched_count: row.touched_count,
        max_boards: row.max_boards,
        board_distribution: row.board_distribution.clone(),
        seal_rate: row.seal_rate,
        promotion_rate: row.promotion_rate,
        yesterday_limit_up_premium: row.yesterday_limit_up_premium,
        losing_effect: row.losing_effect,
        yesterday_limit_up_count: row.yesterday_limit_up_count,
        as_of: row.as_of,
        stale: row.stale,
        source: row.source.clone(),
        computed_at: row.computed_at,
    }
}

fn from_db_sentiment_row(row: SentimentDbRow) -> SentimentRow {
    SentimentRow {
        pool_date: row.pool_date,
        limit_up_count: row.limit_up_count,
        limit_down_count: row.limit_down_count,
        broken_count: row.broken_count,
        touched_count: row.touched_count,
        max_boards: row.max_boards,
        board_distribution: row.board_distribution,
        seal_rate: row.seal_rate,
        promotion_rate: row.promotion_rate,
        yesterday_limit_up_premium: row.yesterday_limit_up_premium,
        losing_effect: row.losing_effect,
        yesterday_limit_up_count: row.yesterday_limit_up_count,
        as_of: row.as_of,
        stale: row.stale,
        source: row.source,
        computed_at: row.computed_at,
    }
}

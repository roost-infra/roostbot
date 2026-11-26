//! 行情缓存仓储（迁移 `0012_market_data.sql`）。
//!
//! 缓存是**派生数据**：这里没有任何跨表不变量，唯一的并发规则是
//! `on conflict (key) do update`——同一 key 以最后一次上游响应为准。
//!
//! 时间戳在数据库里是 `timestamptz`，`FromRow` 直接映射成 `DateTime<Utc>`；
//! 对外（HTTP）再统一格式化成 RFC 3339（UTC，毫秒，`Z`）。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};

/// 一行缓存。`as_of` 是数据时间，`expires_at` 是新鲜期截止。
#[derive(Debug, Clone, FromRow)]
pub struct MarketCacheRow {
    pub key: String,
    pub payload: serde_json::Value,
    pub as_of: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct MarketRepo;

impl MarketRepo {
    /// 读一条缓存。过期与否由调用方按 `expires_at` 判断（过期条目仍可用于 stale）。
    pub async fn get(pool: &PgPool, key: &str) -> Result<Option<MarketCacheRow>, sqlx::Error> {
        sqlx::query_as::<_, MarketCacheRow>(
            "select key, payload, as_of, expires_at from market_cache where key = $1",
        )
        .bind(key)
        .fetch_optional(pool)
        .await
    }

    /// 写入 / 覆盖一条缓存（同一个 key 只保留最新响应）。
    pub async fn put(pool: &PgPool, row: &MarketCacheRow) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into market_cache (key, payload, as_of, expires_at) \
             values ($1, $2, $3, $4) \
             on conflict (key) do update set \
                 payload = excluded.payload, \
                 as_of = excluded.as_of, \
                 expires_at = excluded.expires_at",
        )
        .bind(&row.key)
        .bind(&row.payload)
        .bind(row.as_of)
        .bind(row.expires_at)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 删除 `expires_at < before` 的行（缓存清理；返回删除行数）。
    ///
    /// 幂等：重复执行只影响现存的行。
    pub async fn delete_expired(pool: &PgPool, before: DateTime<Utc>) -> Result<u64, sqlx::Error> {
        let result = sqlx::query("delete from market_cache where expires_at < $1")
            .bind(before)
            .execute(pool)
            .await?;
        Ok(result.rows_affected())
    }
}

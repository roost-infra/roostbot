//! 行情代理层存储的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现一致：
//! - `put` 覆盖同一个 `key`（对应 `on conflict … do update`）；
//! - 过期条目**不删除**（调用方需要它做 stale 回退）；
//! - 健康度是进程内状态，重启即清零（与 PG 实现相同，因为健康度不落库）；
//! - 池子历史按 `(pool_date, kind)` **整组替换**，情绪按 `pool_date` 覆盖，
//!   读顺序与 PG 实现相同（`boards` 降序 → 涨跌幅降序 → symbol 升序）。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};

use super::{
    LimitPoolRow, MarketCacheEntry, MarketHealth, MarketStore, MarketStoreError, SentimentRow,
    UpstreamFailure, apply_failure, apply_success,
};

#[derive(Debug, Default)]
pub struct MemoryMarketStore {
    cache: Mutex<HashMap<String, MarketCacheEntry>>,
    health: Mutex<MarketHealth>,
    limit_pools: Mutex<HashMap<(NaiveDate, String), Vec<LimitPoolRow>>>,
    sentiments: Mutex<HashMap<NaiveDate, SentimentRow>>,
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

    async fn replace_limit_pool_rows(&self, rows: &[LimitPoolRow]) -> Result<(), MarketStoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut pools = self.limit_pools.lock().expect("池子历史锁未被毒化");
        // 与 PG 实现的 delete + insert 等价：本批出现过的 (pool_date, kind) 整组替换。
        let mut groups: Vec<(NaiveDate, String)> = Vec::new();
        for row in rows {
            let key = (row.pool_date, row.kind.clone());
            if !groups.contains(&key) {
                groups.push(key);
            }
        }
        for key in groups {
            pools.insert(key, Vec::new());
        }
        for row in rows {
            pools
                .entry((row.pool_date, row.kind.clone()))
                .or_default()
                .push(row.clone());
        }
        for group in pools.values_mut() {
            group.sort_by(compare_limit_pool_rows);
        }
        Ok(())
    }

    async fn limit_pool_rows(
        &self,
        kind: &str,
        date: NaiveDate,
    ) -> Result<Vec<LimitPoolRow>, MarketStoreError> {
        let pools = self.limit_pools.lock().expect("池子历史锁未被毒化");
        let mut rows = pools
            .get(&(date, kind.to_owned()))
            .cloned()
            .unwrap_or_default();
        rows.sort_by(compare_limit_pool_rows);
        Ok(rows)
    }

    async fn upsert_sentiment_row(&self, row: &SentimentRow) -> Result<(), MarketStoreError> {
        self.sentiments
            .lock()
            .expect("情绪历史锁未被毒化")
            .insert(row.pool_date, row.clone());
        Ok(())
    }

    async fn sentiment_row_history(
        &self,
        limit: usize,
    ) -> Result<Vec<SentimentRow>, MarketStoreError> {
        let sentiments = self.sentiments.lock().expect("情绪历史锁未被毒化");
        let mut rows: Vec<SentimentRow> = sentiments.values().cloned().collect();
        rows.sort_by_key(|row| row.pool_date);
        // 最近 N 天，保持升序（与 PG 实现的"降序 limit 后翻转"一致）。
        let keep_from = rows.len().saturating_sub(limit);
        Ok(rows.split_off(keep_from))
    }
}

/// 与 PG 实现的 `order by boards desc nulls last, change_pct desc nulls last,
/// symbol asc` 对齐：两个实现返回同样的历史顺序（**null 排在最后**，不是最前）。
fn compare_limit_pool_rows(left: &LimitPoolRow, right: &LimitPoolRow) -> Ordering {
    let boards = match (left.boards, right.boards) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    boards
        .then_with(|| match (left.change_pct, right.change_pct) {
            (Some(left), Some(right)) => right.partial_cmp(&left).unwrap_or(Ordering::Equal),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| left.symbol.cmp(&right.symbol))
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

    // ---------------------------------------------------- A 股池子 / 情绪历史

    fn limit_row(symbol: &str, boards: Option<i32>, change_pct: Option<f64>) -> LimitPoolRow {
        LimitPoolRow {
            pool_date: NaiveDate::from_ymd_opt(2026, 11, 27).unwrap(),
            kind: "up".to_owned(),
            symbol: symbol.to_owned(),
            name: symbol.to_owned(),
            market: Some(0),
            price: Some(10.0),
            change_pct,
            amount: None,
            turnover_rate: None,
            float_market_cap: None,
            total_market_cap: None,
            boards,
            first_seal_time: None,
            last_seal_time: None,
            seal_amount: None,
            broken_times: None,
            limit_price: None,
            amplitude: None,
            pe_ratio: None,
            industry: None,
            limit_stat: None,
            captured_at: at(1),
        }
    }

    fn sentiment_row(pool_date: NaiveDate, limit_up_count: i32) -> SentimentRow {
        SentimentRow {
            pool_date,
            limit_up_count,
            limit_down_count: 0,
            broken_count: 1,
            touched_count: limit_up_count + 1,
            max_boards: 2,
            board_distribution: serde_json::json!([]),
            seal_rate: Some(0.5),
            promotion_rate: None,
            yesterday_limit_up_premium: None,
            losing_effect: None,
            yesterday_limit_up_count: None,
            as_of: at(2),
            stale: false,
            source: "eastmoney".to_owned(),
            computed_at: at(3),
        }
    }

    /// 同一 `(pool_date, kind)` 整组替换（旧成员不能残留），顺序镜像 PG：
    /// boards 降序、change_pct 降序、symbol 升序，**null 排最后**。
    #[tokio::test]
    async fn limit_pool_rows_replace_the_group_and_order_nulls_last() {
        let store = MemoryMarketStore::new();
        let date = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        store
            .replace_limit_pool_rows(&[
                limit_row("600001.SH", Some(1), Some(10.0)),
                limit_row("600002.SH", Some(3), Some(20.0)),
                limit_row("600003.SH", Some(3), Some(10.0)),
                limit_row("600004.SH", None, None),
            ])
            .await
            .unwrap();
        let symbols: Vec<&str> = store
            .limit_pool_rows("up", date)
            .await
            .unwrap()
            .iter()
            .map(|row| row.symbol.as_str())
            .collect();
        assert_eq!(
            symbols,
            vec!["600002.SH", "600003.SH", "600001.SH", "600004.SH"],
            "boards 降序 → change_pct 降序 → symbol 升序，null 排最后"
        );

        // 第二批发同一 (date, kind)：旧成员整组清掉。
        store
            .replace_limit_pool_rows(&[limit_row("000001.SZ", Some(2), Some(10.0))])
            .await
            .unwrap();
        let rows = store.limit_pool_rows("up", date).await.unwrap();
        assert_eq!(rows.len(), 1, "整组替换后只剩新成员：{rows:?}");
        assert_eq!(rows[0].symbol, "000001.SZ");
        // 另一个 kind 不受影响。
        assert!(
            store
                .limit_pool_rows("down", date)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// 情绪按 `pool_date` 覆盖；历史返回最近 N 天、按日期升序（趋势图顺序）。
    #[tokio::test]
    async fn sentiment_history_is_upserted_and_ascending() {
        let store = MemoryMarketStore::new();
        for day in [1, 2, 3] {
            let date = NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
            store
                .upsert_sentiment_row(&sentiment_row(date, 100 + day))
                .await
                .unwrap();
        }
        // 同一天再算一次：覆盖，不新增。
        store
            .upsert_sentiment_row(&sentiment_row(
                NaiveDate::from_ymd_opt(2026, 11, 3).unwrap(),
                999,
            ))
            .await
            .unwrap();

        let history = store.sentiment_row_history(20).await.unwrap();
        let dates: Vec<NaiveDate> = history.iter().map(|row| row.pool_date).collect();
        assert_eq!(dates.len(), 3, "同一天只保留一行");
        assert!(
            dates.windows(2).all(|pair| pair[0] < pair[1]),
            "升序：{dates:?}"
        );
        assert_eq!(history[2].limit_up_count, 999, "同日以最后一次计算为准");

        let latest = store.sentiment_row_history(2).await.unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(
            latest[1].pool_date,
            NaiveDate::from_ymd_opt(2026, 11, 3).unwrap()
        );
    }
}

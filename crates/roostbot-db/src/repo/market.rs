//! 行情仓储：派生缓存（迁移 `0012_market_data.sql`）+ A 股历史
//! （迁移 `0049_market_limit_pools.sql`，ADR 0030）。
//!
//! 缓存是**派生数据**：这里没有任何跨表不变量，唯一的并发规则是
//! `on conflict (key) do update`——同一 key 以最后一次上游响应为准。
//!
//! A 股池子历史是**我们自己的事实**（上游不提供历史）：池子按
//! `(pool_date, kind)` **整组替换**（先删后写、单事务，见 [`MarketRepo::replace_limit_pool_rows`]），
//! 情绪按 `pool_date` upsert。时间戳在数据库里是 `timestamptz`，`FromRow` 直接映射成
//! `DateTime<Utc>`；对外（HTTP）再统一格式化成 RFC 3339。
//!
//! 单位与 ADR 0030 一致：金额是**元**，`change_pct` / `turnover_rate` / `amplitude`
//! 是**百分数**，`seal_rate` / `promotion_rate` / `premium` / `losing_effect` 是**小数**。
//! 缺失值为 `null`，不补 0。

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{FromRow, PgPool};

/// 一行缓存。`as_of` 是数据时间，`expires_at` 是新鲜期截止。
#[derive(Debug, Clone, FromRow)]
pub struct MarketCacheRow {
    pub key: String,
    pub payload: serde_json::Value,
    pub as_of: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// `ashare_limit_pool` 的一行（某个交易日某个池子的成员）。
///
/// 金额单位与上游一致（元）；`change_pct` / `turnover_rate` / `amplitude` 是百分数；
/// 缺失字段是 `Option`（上游 `-` 表示缺失，不补 0）。
#[derive(Debug, Clone, FromRow)]
pub struct LimitPoolDbRow {
    pub pool_date: NaiveDate,
    pub kind: String,
    pub symbol: String,
    pub name: String,
    pub market: Option<i16>,
    pub price: Option<f64>,
    pub change_pct: Option<f64>,
    pub amount: Option<f64>,
    pub turnover_rate: Option<f64>,
    pub float_market_cap: Option<f64>,
    pub total_market_cap: Option<f64>,
    pub boards: Option<i32>,
    pub first_seal_time: Option<String>,
    pub last_seal_time: Option<String>,
    pub seal_amount: Option<f64>,
    pub broken_times: Option<i32>,
    pub limit_price: Option<f64>,
    pub amplitude: Option<f64>,
    pub pe_ratio: Option<f64>,
    pub industry: Option<String>,
    pub limit_stat: Option<serde_json::Value>,
    pub captured_at: DateTime<Utc>,
}

/// `ashare_sentiment_daily` 的一行（一天一条）。比率字段是小数。
#[derive(Debug, Clone, FromRow)]
pub struct SentimentDbRow {
    pub pool_date: NaiveDate,
    pub limit_up_count: i32,
    pub limit_down_count: i32,
    pub broken_count: i32,
    pub touched_count: i32,
    pub max_boards: i32,
    pub board_distribution: serde_json::Value,
    pub seal_rate: Option<f64>,
    pub promotion_rate: Option<f64>,
    pub yesterday_limit_up_premium: Option<f64>,
    pub losing_effect: Option<f64>,
    pub yesterday_limit_up_count: Option<i32>,
    pub as_of: DateTime<Utc>,
    pub stale: bool,
    pub source: String,
    pub computed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct MarketRepo;

/// 池子行的列顺序（select / insert 共用，避免两边漂移）。
const LIMIT_POOL_COLUMNS: &str = "pool_date, kind, symbol, name, market, \
     price::float8 as price, change_pct::float8 as change_pct, amount::float8 as amount, \
     turnover_rate::float8 as turnover_rate, \
     float_market_cap::float8 as float_market_cap, \
     total_market_cap::float8 as total_market_cap, boards, first_seal_time, \
     last_seal_time, seal_amount::float8 as seal_amount, broken_times, \
     limit_price::float8 as limit_price, amplitude::float8 as amplitude, \
     pe_ratio::float8 as pe_ratio, industry, limit_stat, captured_at";

/// 情绪行的列顺序（select / upsert 共用）。
const SENTIMENT_COLUMNS: &str = "pool_date, limit_up_count, limit_down_count, broken_count, \
     touched_count, max_boards, board_distribution, seal_rate, promotion_rate, \
     yesterday_limit_up_premium, losing_effect, yesterday_limit_up_count, as_of, stale, \
     source, computed_at";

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

    /// **整组替换**某个（或几组）`(pool_date, kind)` 的池子行：同一事务内先删后写。
    ///
    /// 这是本模块唯一的并发不变量：盘中成员会跨池迁移，只 upsert 会让同一只股票
    /// 同时留在涨停池与炸板池，封板率自相矛盾。调用方应把**同一批快照**一次传入
    /// （通常是一天一个 kind），空切片是 no-op。
    ///
    /// SQL 里对 numeric 列显式 `::numeric`：绑定的 Rust `f64` 是 FLOAT8，显式 cast
    /// 让参数类型没有歧义（读取侧对称地用 `::float8`）。
    pub async fn replace_limit_pool_rows(
        pool: &PgPool,
        rows: &[LimitPoolDbRow],
    ) -> Result<(), sqlx::Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = pool.begin().await?;
        // 一批 row 可能跨 (date, kind)，逐个 group 删除；正常调用只有一个 group。
        let mut groups: Vec<(NaiveDate, String)> = Vec::new();
        for row in rows {
            let group = (row.pool_date, row.kind.clone());
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        for (pool_date, kind) in &groups {
            sqlx::query("delete from ashare_limit_pool where pool_date = $1 and kind = $2")
                .bind(*pool_date)
                .bind(kind)
                .execute(&mut *tx)
                .await?;
        }
        for row in rows {
            sqlx::query(
                "insert into ashare_limit_pool \
                 (pool_date, kind, symbol, name, market, \
                  price, change_pct, amount, turnover_rate, float_market_cap, \
                  total_market_cap, boards, first_seal_time, last_seal_time, seal_amount, \
                  broken_times, limit_price, amplitude, pe_ratio, industry, limit_stat, \
                  captured_at) \
                 values ($1, $2, $3, $4, $5, \
                  $6::numeric, $7::numeric, $8::numeric, $9::numeric, $10::numeric, \
                  $11::numeric, $12, $13, $14, $15::numeric, \
                  $16, $17::numeric, $18::numeric, $19::numeric, $20, $21, $22)",
            )
            .bind(row.pool_date)
            .bind(&row.kind)
            .bind(&row.symbol)
            .bind(&row.name)
            .bind(row.market)
            .bind(row.price)
            .bind(row.change_pct)
            .bind(row.amount)
            .bind(row.turnover_rate)
            .bind(row.float_market_cap)
            .bind(row.total_market_cap)
            .bind(row.boards)
            .bind(&row.first_seal_time)
            .bind(&row.last_seal_time)
            .bind(row.seal_amount)
            .bind(row.broken_times)
            .bind(row.limit_price)
            .bind(row.amplitude)
            .bind(row.pe_ratio)
            .bind(&row.industry)
            .bind(&row.limit_stat)
            .bind(row.captured_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// 读某个池子在某个交易日的全部成员（只读本地历史；上游不提供历史）。
    ///
    /// 顺序：连板数降序 → 涨跌幅降序 → symbol 升序，保证无库 / 有库两种实现
    /// 返回同样的顺序（`MemoryMarketStore` 镜像同一排序）。
    pub async fn limit_pool_rows(
        pool: &PgPool,
        kind: &str,
        date: NaiveDate,
    ) -> Result<Vec<LimitPoolDbRow>, sqlx::Error> {
        sqlx::query_as::<_, LimitPoolDbRow>(&format!(
            "select {LIMIT_POOL_COLUMNS} from ashare_limit_pool \
             where kind = $1 and pool_date = $2 \
             order by boards desc nulls last, change_pct desc nulls last, symbol asc"
        ))
        .bind(kind)
        .bind(date)
        .fetch_all(pool)
        .await
    }

    /// 写入 / 覆盖一天的情绪行（当日盘后会再算一次；历史行不再改）。
    ///
    /// `on conflict (pool_date) do update`：同一天以最后一次计算为准。
    pub async fn upsert_sentiment_row(
        pool: &PgPool,
        row: &SentimentDbRow,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into ashare_sentiment_daily \
             (pool_date, limit_up_count, limit_down_count, broken_count, touched_count, \
              max_boards, board_distribution, seal_rate, promotion_rate, \
              yesterday_limit_up_premium, losing_effect, yesterday_limit_up_count, \
              as_of, stale, source, computed_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, now()) \
             on conflict (pool_date) do update set \
                 limit_up_count = excluded.limit_up_count, \
                 limit_down_count = excluded.limit_down_count, \
                 broken_count = excluded.broken_count, \
                 touched_count = excluded.touched_count, \
                 max_boards = excluded.max_boards, \
                 board_distribution = excluded.board_distribution, \
                 seal_rate = excluded.seal_rate, \
                 promotion_rate = excluded.promotion_rate, \
                 yesterday_limit_up_premium = excluded.yesterday_limit_up_premium, \
                 losing_effect = excluded.losing_effect, \
                 yesterday_limit_up_count = excluded.yesterday_limit_up_count, \
                 as_of = excluded.as_of, \
                 stale = excluded.stale, \
                 source = excluded.source, \
                 computed_at = excluded.computed_at",
        )
        .bind(row.pool_date)
        .bind(row.limit_up_count)
        .bind(row.limit_down_count)
        .bind(row.broken_count)
        .bind(row.touched_count)
        .bind(row.max_boards)
        .bind(&row.board_distribution)
        .bind(row.seal_rate)
        .bind(row.promotion_rate)
        .bind(row.yesterday_limit_up_premium)
        .bind(row.losing_effect)
        .bind(row.yesterday_limit_up_count)
        .bind(row.as_of)
        .bind(row.stale)
        .bind(&row.source)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 最近 `limit` 个交易日的情绪行，按 `pool_date` **升序**返回（趋势图从左到右）。
    pub async fn sentiment_row_history(
        pool: &PgPool,
        limit: usize,
    ) -> Result<Vec<SentimentDbRow>, sqlx::Error> {
        // 先取最近 N 天（降序），再翻转成升序；`limit` 在 SQL 里用 i64。
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = sqlx::query_as::<_, SentimentDbRow>(&format!(
            "select {SENTIMENT_COLUMNS} from ashare_sentiment_daily \
             order by pool_date desc limit $1"
        ))
        .bind(limit)
        .fetch_all(pool)
        .await?;
        rows.reverse();
        Ok(rows)
    }
}

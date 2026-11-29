//! 每日市场洞察仓储（迁移 `0050_market_insights.sql`，ADR 0033）。
//!
//! 并发规则只有一条，写在唯一索引上：`unique (user_id, generation_key)`。
//! [`InsightRepo::claim`] 先 `insert ... on conflict do nothing` 抢行；抢不到
//! 就在同一事务里 `for update` 读回既有行：
//!
//! - `completed` → 直接复用（幂等，不重新调模型）；
//! - `generating` 且没过期 → `InProgress`（API 回 409，不并发烧钱）；
//! - `failed` / 超时未完成的 `generating` → CAS 回 `generating` 重试。
//!
//! 时间戳统一 `timestamptz`，读取侧映射成 `DateTime<Utc>`；对外 HTTP 再格式化成
//! RFC 3339（与其它 store 一致）。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 一行洞察。`*_json` 是模型输出的结构化部分。
#[derive(Debug, Clone, FromRow)]
pub struct InsightRow {
    pub id: Uuid,
    pub user_id: String,
    pub kind: String,
    pub generation_key: String,
    pub status: String,
    pub headline: String,
    pub summary: String,
    pub topics: serde_json::Value,
    pub content: serde_json::Value,
    pub sources: serde_json::Value,
    pub model: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// 一次生成的最终内容。`headline` / `summary` 由 API 层保证非空。
#[derive(Debug, Clone, Default)]
pub struct InsightCompletion {
    pub headline: String,
    pub summary: String,
    pub topics: serde_json::Value,
    pub content: serde_json::Value,
    pub sources: serde_json::Value,
    pub model: Option<String>,
}

/// 抢占的结果。
#[derive(Debug)]
pub enum ClaimOutcome {
    /// 本次请求拿到了生成权（新行或接管失败行）。
    Claimed(InsightRow),
    /// 已有完成行：直接复用，不调模型。
    Completed(InsightRow),
    /// 另一个请求正在生成：不并发调用模型。
    InProgress(InsightRow),
}

const COLUMNS: &str = "id, user_id, kind, generation_key, status, headline, summary, \
     topics, content, sources, model, error, created_at, completed_at";

#[derive(Debug, Clone, Default)]
pub struct InsightRepo;

impl InsightRepo {
    /// 抢占当日生成权。`stale_before` 之前的 `generating` 行视为进程崩溃遗留，
    /// 允许接管；在这之后仍在跑的行返回 [`ClaimOutcome::InProgress`]。
    pub async fn claim(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        kind: &str,
        generation_key: &str,
        stale_before: DateTime<Utc>,
    ) -> Result<ClaimOutcome, sqlx::Error> {
        let mut tx = pool.begin().await?;

        let insert = format!(
            "insert into market_insights (id, user_id, kind, generation_key, status) \
             values ($1, $2, $3, $4, 'generating') \
             on conflict (user_id, generation_key) do nothing \
             returning {COLUMNS}"
        );
        if let Some(row) = sqlx::query_as::<_, InsightRow>(&insert)
            .bind(id)
            .bind(user_id)
            .bind(kind)
            .bind(generation_key)
            .fetch_optional(&mut *tx)
            .await?
        {
            tx.commit().await?;
            return Ok(ClaimOutcome::Claimed(row));
        }

        // 抢不到：锁住既有行再判断状态，避免两个请求同时接管同一行。
        let select = format!(
            "select {COLUMNS} from market_insights \
             where user_id = $1 and generation_key = $2 for update"
        );
        let existing = sqlx::query_as::<_, InsightRow>(&select)
            .bind(user_id)
            .bind(generation_key)
            .fetch_one(&mut *tx)
            .await?;

        let outcome = if existing.status == "completed" {
            ClaimOutcome::Completed(existing)
        } else if existing.status == "generating" && existing.created_at > stale_before {
            ClaimOutcome::InProgress(existing)
        } else {
            // failed，或超过 stale 窗口的 generating：接管并重置时间。
            let update = format!(
                "update market_insights set status = 'generating', error = null, \
                     completed_at = null, created_at = now() \
                 where id = $1 returning {COLUMNS}"
            );
            let row = sqlx::query_as::<_, InsightRow>(&update)
                .bind(existing.id)
                .fetch_one(&mut *tx)
                .await?;
            ClaimOutcome::Claimed(row)
        };

        tx.commit().await?;
        Ok(outcome)
    }

    /// 把生成权落成完成行。只有 `generating` 行能被完成（CAS），
    /// 并发下不会覆盖另一个请求刚写完的结果。
    pub async fn complete(
        pool: &PgPool,
        id: Uuid,
        completion: &InsightCompletion,
    ) -> Result<Option<InsightRow>, sqlx::Error> {
        let sql = format!(
            "update market_insights set \
                 status = 'completed', headline = $2, summary = $3, topics = $4, \
                 content = $5, sources = $6, model = $7, error = null, completed_at = now() \
             where id = $1 and status = 'generating' \
             returning {COLUMNS}"
        );
        sqlx::query_as::<_, InsightRow>(&sql)
            .bind(id)
            .bind(&completion.headline)
            .bind(&completion.summary)
            .bind(&completion.topics)
            .bind(&completion.content)
            .bind(&completion.sources)
            .bind(&completion.model)
            .fetch_optional(pool)
            .await
    }

    /// 把生成权标成失败，保留行供前端看错误，也允许下一次 generate 重试。
    pub async fn fail(pool: &PgPool, id: Uuid, error: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update market_insights set status = 'failed', error = $2 \
             where id = $1 and status = 'generating'",
        )
        .bind(id)
        .bind(error)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 按 id + 用户读一行。越权与不存在同形（`None`）。
    pub async fn get(
        pool: &PgPool,
        user_id: &str,
        id: Uuid,
    ) -> Result<Option<InsightRow>, sqlx::Error> {
        let sql = format!("select {COLUMNS} from market_insights where id = $1 and user_id = $2");
        sqlx::query_as::<_, InsightRow>(&sql)
            .bind(id)
            .bind(user_id)
            .fetch_optional(pool)
            .await
    }

    /// 当前用户从 `since` 起的完成行（今日列表），最新在前。
    pub async fn list_since(
        pool: &PgPool,
        user_id: &str,
        since: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<InsightRow>, sqlx::Error> {
        let sql = format!(
            "select {COLUMNS} from market_insights \
             where user_id = $1 and status = 'completed' and created_at >= $2 \
             order by created_at desc, id desc limit $3"
        );
        sqlx::query_as::<_, InsightRow>(&sql)
            .bind(user_id)
            .bind(since)
            .bind(limit)
            .fetch_all(pool)
            .await
    }
}

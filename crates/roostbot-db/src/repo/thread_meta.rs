//! 线程元数据仓储（批次 3.5）：反馈 / 已读 / 定时唤醒 / 市场观察。
//!
//! 这四件事都不是「线程历史」，但都挂在 `thread_id` 上、都以 `user_id` 隔离，
//! 所以共用一张仓储文件与一个 store trait（[`crate::thread_meta::ThreadMetaStore`]），
//! 不再为每个功能开一个 trait。
//!
//! 并发原语：
//! - 反馈 / 已读 / 市场观察：主键 `(thread_id, user_id)` + `on conflict do update`；
//! - 唤醒：`for update skip locked` 认领到期行，认领与置 `fired` 在同一条 SQL 里，
//!   多 worker 同时扫也只有一行被拿到（与 automations 的 `claim_due` 同构）。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct FeedbackRow {
    pub thread_id: Uuid,
    pub user_id: String,
    pub rating: String,
    pub comment: Option<String>,
    pub item_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewFeedbackRow {
    pub thread_id: Uuid,
    pub user_id: String,
    pub rating: String,
    pub comment: Option<String>,
    pub item_id: Option<Uuid>,
}

#[derive(Debug, Clone, FromRow)]
pub struct WakeupRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub user_id: String,
    pub fire_at: String,
    pub prompt: String,
    pub status: String,
    pub created_at: String,
    pub fired_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewWakeupRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub user_id: String,
    pub fire_at: String,
    pub prompt: String,
}

const FEEDBACK_COLUMNS: &str = "thread_id, user_id, rating, comment, item_id, \
     created_at::text as created_at, updated_at::text as updated_at";
const WAKEUP_COLUMNS: &str = "id, thread_id, user_id, fire_at::text as fire_at, prompt, status, \
     created_at::text as created_at, fired_at::text as fired_at";

/// `update ... from due` 里的 `returning`：`due` 也有 `id` 列，不带表别名的
/// `returning id` 会被 PG 判 `column reference "id" is ambiguous`（worker 每 5 秒
/// 一条错误日志）。别名必须与 update 的 target 一致。
const WAKEUP_COLUMNS_QUALIFIED: &str = "w.id, w.thread_id, w.user_id, w.fire_at::text as fire_at, w.prompt, w.status, \
     w.created_at::text as created_at, w.fired_at::text as fired_at";

#[derive(Debug, Clone, Default)]
pub struct ThreadMetaRepo;

impl ThreadMetaRepo {
    // ------------------------------------------------------------ 反馈

    pub async fn feedback_get(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
    ) -> Result<Option<FeedbackRow>, sqlx::Error> {
        sqlx::query_as::<_, FeedbackRow>(&format!(
            "select {FEEDBACK_COLUMNS} from thread_feedback \
             where thread_id = $1 and user_id = $2"
        ))
        .bind(thread_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    /// 覆盖写：同一用户重复提交只有一行，`created_at` 保留首次时间。
    pub async fn feedback_upsert(
        pool: &PgPool,
        row: &NewFeedbackRow,
    ) -> Result<FeedbackRow, sqlx::Error> {
        sqlx::query_as::<_, FeedbackRow>(&format!(
            "insert into thread_feedback (thread_id, user_id, rating, comment, item_id) \
             values ($1, $2, $3, $4, $5) \
             on conflict (thread_id, user_id) do update \
                 set rating = excluded.rating, comment = excluded.comment, \
                     item_id = excluded.item_id, updated_at = now() \
             returning {FEEDBACK_COLUMNS}"
        ))
        .bind(row.thread_id)
        .bind(&row.user_id)
        .bind(&row.rating)
        .bind(&row.comment)
        .bind(row.item_id)
        .fetch_one(pool)
        .await
    }

    pub async fn feedback_delete(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let affected =
            sqlx::query("delete from thread_feedback where thread_id = $1 and user_id = $2")
                .bind(thread_id)
                .bind(user_id)
                .execute(pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }

    // ------------------------------------------------------------ 已读

    pub async fn seen_get(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        let row: Option<(i64,)> = sqlx::query_as(
            "select last_seen_item_seq from thread_seen where thread_id = $1 and user_id = $2",
        )
        .bind(thread_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(seq,)| seq))
    }

    /// 已读游标只前进不后退：晚到的旧请求不能把已读位置拨回去。
    pub async fn seen_set(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
        seq: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into thread_seen (thread_id, user_id, last_seen_item_seq) \
             values ($1, $2, $3) \
             on conflict (thread_id, user_id) do update \
                 set last_seen_item_seq = greatest(thread_seen.last_seen_item_seq, excluded.last_seen_item_seq), \
                     updated_at = now()",
        )
        .bind(thread_id)
        .bind(user_id)
        .bind(seq)
        .execute(pool)
        .await?;
        Ok(())
    }

    // ------------------------------------------------------------ 唤醒

    pub async fn wakeup_insert(
        pool: &PgPool,
        row: &NewWakeupRow,
    ) -> Result<WakeupRow, sqlx::Error> {
        sqlx::query_as::<_, WakeupRow>(&format!(
            "insert into thread_wakeups (id, thread_id, user_id, fire_at, prompt) \
             values ($1, $2, $3, $4::timestamptz, $5) \
             returning {WAKEUP_COLUMNS}"
        ))
        .bind(row.id)
        .bind(row.thread_id)
        .bind(&row.user_id)
        .bind(&row.fire_at)
        .bind(&row.prompt)
        .fetch_one(pool)
        .await
    }

    pub async fn wakeup_list(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
    ) -> Result<Vec<WakeupRow>, sqlx::Error> {
        sqlx::query_as::<_, WakeupRow>(&format!(
            "select {WAKEUP_COLUMNS} from thread_wakeups \
             where thread_id = $1 and user_id = $2 order by fire_at asc"
        ))
        .bind(thread_id)
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// 取消 pending 的唤醒。`ids` 为空且 `all` 为真 = 取消该线程全部。
    pub async fn wakeup_cancel(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
        ids: Option<&[Uuid]>,
        all: bool,
    ) -> Result<u64, sqlx::Error> {
        let affected = sqlx::query(
            "update thread_wakeups set status = 'cancelled' \
             where thread_id = $1 and user_id = $2 and status = 'pending' \
               and ($4 or ($3::uuid[] is not null and id = any($3)))",
        )
        .bind(thread_id)
        .bind(user_id)
        .bind(ids)
        .bind(all)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected)
    }

    /// 认领到期唤醒：`pending` + `fire_at <= now`，认领即置 `fired`。
    ///
    /// `for update skip locked` 让并发 worker 跳过被锁的行；CTE 里先锁后 update，
    /// 同一条行不会被两个 worker 认领。
    pub async fn wakeup_claim_due(
        pool: &PgPool,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<WakeupRow>, sqlx::Error> {
        sqlx::query_as::<_, WakeupRow>(&format!(
            "with due as ( \
                 select id from thread_wakeups \
                 where status = 'pending' and fire_at <= $1 \
                 order by fire_at asc limit $2 for update skip locked \
             ) \
             update thread_wakeups w set status = 'fired', fired_at = now() \
             from due where w.id = due.id \
             returning {WAKEUP_COLUMNS_QUALIFIED}"
        ))
        .bind(now)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    // ------------------------------------------------------ 市场观察

    pub async fn market_watch_set(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
        symbols: &[String],
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into thread_market_watch (thread_id, user_id, symbols, updated_at)              values ($1, $2, $3, now())              on conflict (thread_id, user_id) do update              set symbols = excluded.symbols, updated_at = now()",
        )
        .bind(thread_id)
        .bind(user_id)
        .bind(symbols)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn market_watch_get(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Vec<String>>, sqlx::Error> {
        let row: Option<(Vec<String>,)> = sqlx::query_as(
            "select symbols from thread_market_watch where thread_id = $1 and user_id = $2",
        )
        .bind(thread_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(symbols,)| symbols))
    }
}

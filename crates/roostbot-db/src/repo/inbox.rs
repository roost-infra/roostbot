//! 线程收件箱仓储（迁移 `0032_thread_inbox.sql`）。
//!
//! 并发原语只有一条，但它是整个功能的支点：**claim = 一条
//! `update … where status = 'pending' … returning`**。Postgres 在行级锁上把
//! "判断 + 改状态" 合成一个原子动作，所以两个 worker 同时抢同一条时只有一个
//! 能拿到 `returning` 的行；另一个拿到零行。
//!
//! 为什么不用 `select … for update` 再 `update`：那需要事务包住两条语句，
//! 而这一层不持有事务（`InboxStore` 的每个方法都是独立动作）。单条
//! `update … returning` 让"拿走"与"标记拿走"不可分割——这与 DSH 在**单线程
//! 驱动内**用一次同步 `splice` 同时消费两个 pending 列表是同一个原子性论证，
//! 只是我们把临界区交给了数据库行锁。
//!
//! 两个 claim 的差异：
//! - `claim_steering(run_id)`：按 run 取**全部** pending steer（每步一次）；
//! - `claim_next_queued(thread_id)`：按到达顺序取**一条**（回合边界一次），
//!   且不限 kind——回合已经结束，残留的 steer 也只能按 queued 处理，
//!   否则它永远等不到自己的 run（竞态窗口里插进来的消息会丢）。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 一行收件箱。`claimed_at` 为 `None` = 还没被取走。
#[derive(Debug, Clone, FromRow)]
pub struct InboxRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub user_id: String,
    pub run_id: Option<Uuid>,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub idempotency_key: Option<String>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// `append` 的入参（借用，避免一次插入 clone 一堆 String）。
#[derive(Debug, Clone)]
pub struct NewInboxRow<'a> {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub user_id: &'a str,
    pub run_id: Option<Uuid>,
    pub kind: &'a str,
    pub content: &'a str,
    /// 空 = 没有附件（v1 只接受空数组）。
    pub attachments: &'a serde_json::Value,
    pub idempotency_key: Option<&'a str>,
}

/// 时间戳统一成 UTC、毫秒、`Z`；字符串序 = 时间序（与其它仓储一致）。
const COLUMNS: &str = "id, thread_id, user_id, run_id, kind, content, status, \
     idempotency_key, claimed_at, created_at";

#[derive(Debug, Clone, Default)]
pub struct InboxRepo;

impl InboxRepo {
    /// 插入一条 pending 消息。
    ///
    /// `on conflict (thread_id, idempotency_key) do update` 是幂等的唯一权威：
    /// 同一 `Idempotency-Key` 重放时**不新增行**，直接返回第一次的那一行
    /// （连 `id` 都相同，所以 202 的 `inbox_id` 稳定）。普通消息的
    /// `idempotency_key` 为 `NULL`，部分唯一索引不管它们，因此不会互相冲突。
    pub async fn append(pool: &PgPool, row: &NewInboxRow<'_>) -> Result<InboxRow, sqlx::Error> {
        sqlx::query_as::<_, InboxRow>(&format!(
            "insert into thread_inbox \
                 (id, thread_id, user_id, run_id, kind, content, attachments, idempotency_key) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             on conflict (thread_id, idempotency_key) where idempotency_key is not null \
             do update set idempotency_key = excluded.idempotency_key \
             returning {COLUMNS}"
        ))
        .bind(row.id)
        .bind(row.thread_id)
        .bind(row.user_id)
        .bind(row.run_id)
        .bind(row.kind)
        .bind(row.content)
        .bind(row.attachments)
        .bind(row.idempotency_key)
        .fetch_one(pool)
        .await
    }

    /// 取走该 run 的**全部** pending steer（按到达顺序），返回取走的行。
    ///
    /// 单条 `update … returning`：`for update skip locked` 只用来在多个消费者
    /// （理论上同一 run 只有一个引擎，但重试/重启可能短暂重叠）之间不互相阻塞；
    /// 被跳过的行下一步还会再被尝试，不会丢。
    pub async fn claim_steering(pool: &PgPool, run_id: Uuid) -> Result<Vec<InboxRow>, sqlx::Error> {
        sqlx::query_as::<_, InboxRow>(&format!(
            "with claimed as ( \
                 update thread_inbox set status = 'claimed', claimed_at = now() \
                 where id in ( \
                     select id from thread_inbox \
                     where run_id = $1 and status = 'pending' and kind = 'steer' \
                     order by created_at, id \
                     for update skip locked \
                 ) \
                 returning {COLUMNS} \
             ) \
             select * from claimed order by created_at, id"
        ))
        .bind(run_id)
        .fetch_all(pool)
        .await
    }

    /// 回合边界取走**一条** pending（到达顺序最早的那条，任何 kind）。
    ///
    /// 一次只取一条：每条 queued prompt 开一个自己的回合（与 DSH 的
    /// "one queued prompt" 一致）。不限 kind 的理由见模块文档。
    pub async fn claim_next_queued(
        pool: &PgPool,
        thread_id: Uuid,
    ) -> Result<Option<InboxRow>, sqlx::Error> {
        sqlx::query_as::<_, InboxRow>(&format!(
            "with next as ( \
                 select id from thread_inbox \
                 where thread_id = $1 and status = 'pending' \
                 order by created_at, id \
                 limit 1 \
                 for update skip locked \
             ) \
             update thread_inbox set status = 'claimed', claimed_at = now() \
             where id in (select id from next) \
             returning {COLUMNS}"
        ))
        .bind(thread_id)
        .fetch_optional(pool)
        .await
    }

    /// 撤销一条 pending；返回是否真的撤销了（已 claim / 已取消 → false）。
    pub async fn cancel(pool: &PgPool, thread_id: Uuid, id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update thread_inbox set status = 'cancelled' \
             where id = $1 and thread_id = $2 and status = 'pending'",
        )
        .bind(id)
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 消费确认：`claimed → delivered`。
    pub async fn deliver(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update thread_inbox set status = 'delivered' \
             where id = $1 and status = 'claimed'",
        )
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 消费失败回滚：`claimed → pending`（下个回合边界会再试）。
    pub async fn requeue(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update thread_inbox set status = 'pending', claimed_at = null \
             where id = $1 and status = 'claimed'",
        )
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 线程当前 pending 列表（UI 显示"还有 2 条待发送"）。
    pub async fn list_pending(
        pool: &PgPool,
        thread_id: Uuid,
    ) -> Result<Vec<InboxRow>, sqlx::Error> {
        sqlx::query_as::<_, InboxRow>(&format!(
            "select {COLUMNS} from thread_inbox \
             where thread_id = $1 and status = 'pending' \
             order by created_at, id"
        ))
        .bind(thread_id)
        .fetch_all(pool)
        .await
    }
}

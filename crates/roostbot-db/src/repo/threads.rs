//! 线程仓储。
//!
//! 并发原语：主键上的 `insert … on conflict (id) do update`。POST 消息时
//! "线程不存在则创建" 靠它一次往返完成，不需要先查再插（会有竞态）。
//!
//! `parent_thread_id` 是子代理的父子关系（ADR 0006：子代理就是另一个 thread，
//! 一列就够），由迁移 `0014_share_links.sql` 加上；子代理的只读查询只读这一列。

use roostbot_core::ThreadId;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

const THREAD_COLUMNS: &str = "id, user_id, title, workspace_id, parent_thread_id, bot_id, settings, \
     updated_at::text as updated_at";

#[derive(Debug, Clone, FromRow)]
pub struct ThreadRow {
    pub id: Uuid,
    pub user_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<Uuid>,
    /// 非空 = 这是某个父线程的子代理线程。
    pub parent_thread_id: Option<Uuid>,
    /// 非空 = 这条线程属于哪个 bot 身份（批次 6b，见迁移 `0021_bot_identity.sql`）。
    pub bot_id: Option<Uuid>,
    pub settings: serde_json::Value,
    /// RFC 3339（SQL 里 `updated_at::text`）。
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadRepo;

impl ThreadRepo {
    /// 幂等创建：已存在时只刷新 `updated_at`，不改 owner。
    ///
    /// `parent_thread_id` / `bot_id` 只在首次插入时写入（父线程与身份对已有线程不可变）；
    /// 已存在的行不动它，与 `workspace_id` 的 `coalesce` 语义一致——重复 create 不能把
    /// 子代理"升格"成根线程，也不能把一条已有身份的线程换到别的 bot 上。
    pub async fn upsert(
        pool: &PgPool,
        thread_id: ThreadId,
        user_id: &str,
        title: Option<&str>,
        workspace_id: Option<Uuid>,
        parent_thread_id: Option<Uuid>,
        bot_id: Option<Uuid>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into threads (id, user_id, title, workspace_id, parent_thread_id, bot_id) \
             values ($1, $2, $3, $4, $5, $6) \
             on conflict (id) do update set updated_at = now(), \
                 workspace_id = coalesce(threads.workspace_id, excluded.workspace_id), \
                 bot_id = coalesce(threads.bot_id, excluded.bot_id)",
        )
        .bind(thread_id.as_uuid())
        .bind(user_id)
        .bind(title)
        .bind(workspace_id)
        .bind(parent_thread_id)
        .bind(bot_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 给线程盖一次 bot 身份。返回是否真的改到了行。
    ///
    /// `force = false`（默认语义）：`where bot_id is null`——已经带身份的线程不再写，
    /// 这就是"legacy 线程首次使用时盖一次"。`force = true`：线程原来的 bot 已删或
    /// 不属于这个用户，改绑到地方的默认（resolver 的 rebind 分支）。
    ///
    /// **不动 `updated_at`**：这是归属元数据，不是一次读写；
    /// 让它参与排序会把"首次发消息"变成线程列表里的一次跳动。
    pub async fn stamp_bot(
        pool: &PgPool,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, sqlx::Error> {
        let rows = if force {
            sqlx::query("update threads set bot_id = $2 where id = $1")
                .bind(thread_id.as_uuid())
                .bind(bot_id)
                .execute(pool)
                .await?
                .rows_affected()
        } else {
            sqlx::query("update threads set bot_id = $2 where id = $1 and bot_id is null")
                .bind(thread_id.as_uuid())
                .bind(bot_id)
                .execute(pool)
                .await?
                .rows_affected()
        };
        Ok(rows > 0)
    }

    pub async fn get(pool: &PgPool, thread_id: ThreadId) -> Result<Option<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads where id = $1"
        ))
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    pub async fn list(pool: &PgPool, limit: usize) -> Result<Vec<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads order by updated_at desc limit $1"
        ))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 子代理线程：`parent_thread_id is not null`，且归属该用户（不跨用户泄露）。
    ///
    /// `parent` 为 `Some` 时只取该父线程的直接子代理。
    pub async fn list_children(
        pool: &PgPool,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads \
             where user_id = $1 and parent_thread_id is not null \
               and ($2::uuid is null or parent_thread_id = $2) \
             order by updated_at desc limit $3"
        ))
        .bind(user_id)
        .bind(parent.map(|thread_id| thread_id.as_uuid()))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }
}

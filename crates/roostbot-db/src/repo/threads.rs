//! 线程仓储。
//!
//! 并发原语：主键上的 `insert … on conflict (id) do update`。POST 消息时
//! "线程不存在则创建" 靠它一次往返完成，不需要先查再插（会有竞态）。
//!
//! `parent_thread_id` 是子代理的父子关系（ADR 0006：子代理就是另一个 thread，
//! 一列就够），由迁移 `0014_share_links.sql` 加上；子代理的只读查询只读这一列。
//!
//! 生命周期（批次 3.5，迁移 `0019_thread_lifecycle.sql`）：
//! - `archived_at` 非空 = 已归档；`GET /threads` 默认只列未归档；
//! - `deleted_at` 非空 = 软删；**所有读路径都加 `deleted_at is null`**，
//!   删除本身是一条 update，历史行保留；
//! - 列表游标是 `(updated_at, id)`：同毫秒的线程靠 id 兜底，不依赖 offset。

use roostbot_core::ThreadId;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

const THREAD_COLUMNS: &str = "id, user_id, title, workspace_id, parent_thread_id, bot_id, settings, \
     pinned, archived_at::text as archived_at, deleted_at::text as deleted_at, \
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
    /// 置顶（issue #30，迁移 `0044_thread_tuning.sql`）。列表按它排在最前。
    pub pinned: bool,
    /// 非空 = 已归档。
    pub archived_at: Option<String>,
    /// 非空 = 已软删（历史行仍保留）。
    pub deleted_at: Option<String>,
    /// RFC 3339（SQL 里 `updated_at::text`）。
    pub updated_at: String,
}

/// 线程列表游标：上一页最后一条的 `(updated_at, id)`。
///
/// PG 只用 `id` 回查该行的 `updated_at`（避免解析时间字符串），
/// 内存实现两者都用；两条路径的排序键一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCursor {
    pub updated_at: String,
    pub id: Uuid,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadRepo;

impl ThreadRepo {
    /// 幂等创建：已存在时只刷新 `updated_at`，不改 owner。
    ///
    /// `parent_thread_id` / `bot_id` 只在首次插入时写入（父线程与身份对已有线程不可变）；
    /// 已存在的行不动它，与 `workspace_id` 的 `coalesce` 语义一致——重复 create 不能把
    /// 子代理"升格"成根线程，也不能把一条已有身份的线程换到别的 bot 上。
    /// 已软删的行**不复活**：`deleted_at` 保持不变，上层据此回 404。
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

    /// 解除子代理的父子关联（`DELETE /subagents/{name}`）：只清 `parent_thread_id`。
    ///
    /// 线程本身保留（历史是事实）；返回是否真的改到了行。
    pub async fn detach_parent(pool: &PgPool, thread_id: Uuid) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update threads set parent_thread_id = null, updated_at = now() \
             where id = $1 and parent_thread_id is not null and deleted_at is null",
        )
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    pub async fn get(pool: &PgPool, thread_id: ThreadId) -> Result<Option<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads where id = $1 and deleted_at is null"
        ))
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 行存在且已软删。给「已删线程不能再起回合」用：`get` 对两种不存在都返回 `None`，
    /// 不能据此把「已删」误判成「首次创建」。
    pub async fn is_deleted(pool: &PgPool, thread_id: ThreadId) -> Result<bool, sqlx::Error> {
        let (deleted,): (bool,) = sqlx::query_as(
            "select exists(select 1 from threads where id = $1 and deleted_at is not null)",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(pool)
        .await?;
        Ok(deleted)
    }

    pub async fn list(pool: &PgPool, limit: usize) -> Result<Vec<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads where deleted_at is null \
             order by updated_at desc limit $1"
        ))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 分页列表：只列该用户、未删、归档状态匹配的线程。
    ///
    /// 游标用 `(updated_at, id) < (cursor.updated_at, cursor.id)` 的行比较；
    /// `cursor.updated_at` 由子查询按 id 回查（客户端不该传时间串），
    /// 这样不用在 Rust 侧解析 PostgreSQL 的时间文本。
    pub async fn list_page(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
        cursor: Option<ThreadCursor>,
        archived: bool,
        workspace_id: Option<Uuid>,
    ) -> Result<Vec<ThreadRow>, sqlx::Error> {
        let cursor_id = cursor.as_ref().map(|cursor| cursor.id);
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {columns} from threads t \
             where t.user_id = $1 and t.deleted_at is null \
               and (t.archived_at is not null) = $2 \
               and ($5::uuid is null or t.workspace_id = $5) \
               and ($3::uuid is null or (t.updated_at, t.id) < ( \
                     select c.updated_at, c.id from threads c \
                     where c.id = $3 and c.user_id = $1)) \
             order by t.updated_at desc, t.id desc limit $4",
            columns = THREAD_COLUMNS.replace(", ", ", t."),
        ))
        .bind(user_id)
        .bind(archived)
        .bind(cursor_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(workspace_id)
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
             where user_id = $1 and parent_thread_id is not null and deleted_at is null \
               and ($2::uuid is null or parent_thread_id = $2) \
             order by updated_at desc limit $3"
        ))
        .bind(user_id)
        .bind(parent.map(|thread_id| thread_id.as_uuid()))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 改标题 / 归档 / 置顶。不存在的线程返回 `None`。
    ///
    /// `title` 的三态：`None` = 不改，`Some(None)` = 清空，`Some(Some(v))` = 写入。
    pub async fn update(
        pool: &PgPool,
        thread_id: ThreadId,
        title: Option<Option<String>>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> Result<Option<ThreadRow>, sqlx::Error> {
        let (set_title, new_title) = match &title {
            Some(value) => (true, value.clone()),
            None => (false, None),
        };
        let affected = sqlx::query(
            "update threads set \
                 title = case when $2 then $3 else title end, \
                 archived_at = case when $4::boolean is null then archived_at \
                                    when $4 then now() else null end, \
                 pinned = coalesce($5::boolean, pinned), \
                 updated_at = now() \
             where id = $1 and deleted_at is null",
        )
        .bind(thread_id.as_uuid())
        .bind(set_title)
        .bind(new_title)
        .bind(archived)
        .bind(pinned)
        .execute(pool)
        .await?
        .rows_affected();
        if affected == 0 {
            return Ok(None);
        }
        Self::get(pool, thread_id).await
    }

    /// 软删。**同一条 SQL 里挡住在跑的回合**：先查再删会有竞态。
    ///
    /// 返回 `true` 表示本次删除生效；`false` 表示行不存在、已删，
    /// 或仍有 running 的 run——调用方再用 [`ThreadRepo::get`] / [`ThreadRepo::has_running`]
    /// 区分 404 与 409。
    pub async fn soft_delete(pool: &PgPool, thread_id: ThreadId) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update threads t set deleted_at = now(), updated_at = now() \
             where t.id = $1 and t.deleted_at is null \
               and not exists (select 1 from runs r \
                               where r.thread_id = t.id and r.status = 'running')",
        )
        .bind(thread_id.as_uuid())
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    pub async fn has_running(pool: &PgPool, thread_id: ThreadId) -> Result<bool, sqlx::Error> {
        let (running,): (bool,) = sqlx::query_as(
            "select exists(select 1 from runs where thread_id = $1 and status = 'running')",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(pool)
        .await?;
        Ok(running)
    }
}

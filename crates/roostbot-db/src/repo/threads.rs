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

const THREAD_COLUMNS: &str = "id, user_id, title, workspace_id, parent_thread_id, settings, \
     updated_at::text as updated_at";

#[derive(Debug, Clone, FromRow)]
pub struct ThreadRow {
    pub id: Uuid,
    pub user_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<Uuid>,
    /// 非空 = 这是某个父线程的子代理线程。
    pub parent_thread_id: Option<Uuid>,
    pub settings: serde_json::Value,
    /// RFC 3339（SQL 里 `updated_at::text`）。
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadRepo;

impl ThreadRepo {
    /// 幂等创建：已存在时只刷新 `updated_at`，不改 owner。
    ///
    /// `parent_thread_id` 只在首次插入时写入（父线程不可变）；已存在的行不动它，
    /// 与 `workspace_id` 的 `coalesce` 语义一致——重复 create 不能把子代理"升格"成根线程。
    pub async fn upsert(
        pool: &PgPool,
        thread_id: ThreadId,
        user_id: &str,
        title: Option<&str>,
        workspace_id: Option<uuid::Uuid>,
        parent_thread_id: Option<uuid::Uuid>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into threads (id, user_id, title, workspace_id, parent_thread_id) \
             values ($1, $2, $3, $4, $5) \
             on conflict (id) do update set updated_at = now(), \
                 workspace_id = coalesce(threads.workspace_id, excluded.workspace_id)",
        )
        .bind(thread_id.as_uuid())
        .bind(user_id)
        .bind(title)
        .bind(workspace_id)
        .bind(parent_thread_id)
        .execute(pool)
        .await?;
        Ok(())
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

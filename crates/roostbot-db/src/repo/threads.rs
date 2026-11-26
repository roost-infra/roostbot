//! 线程仓储。
//!
//! 并发原语：主键上的 `insert … on conflict (id) do update`。POST 消息时
//! "线程不存在则创建" 靠它一次往返完成，不需要先查再插（会有竞态）。

use roostbot_core::ThreadId;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct ThreadRow {
    pub id: Uuid,
    pub user_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<Uuid>,
    pub settings: serde_json::Value,
    /// RFC 3339（SQL 里 `updated_at::text`）。
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadRepo;

impl ThreadRepo {
    /// 幂等创建：已存在时只刷新 `updated_at`，不改 owner。
    pub async fn upsert(
        pool: &PgPool,
        thread_id: ThreadId,
        user_id: &str,
        title: Option<&str>,
        workspace_id: Option<uuid::Uuid>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into threads (id, user_id, title, workspace_id) values ($1, $2, $3, $4) \
             on conflict (id) do update set updated_at = now(), \
                 workspace_id = coalesce(threads.workspace_id, excluded.workspace_id)",
        )
        .bind(thread_id.as_uuid())
        .bind(user_id)
        .bind(title)
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn get(pool: &PgPool, thread_id: ThreadId) -> Result<Option<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>("select id, user_id, title, workspace_id, settings, updated_at::text as updated_at from threads where id = $1")
            .bind(thread_id.as_uuid())
            .fetch_optional(pool)
            .await
    }

    pub async fn list(pool: &PgPool, limit: usize) -> Result<Vec<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(
            "select id, user_id, title, workspace_id, settings, updated_at::text as updated_at from threads order by updated_at desc limit $1",
        )
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }
}

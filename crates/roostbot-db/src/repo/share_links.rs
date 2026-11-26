//! 分享链接仓储。
//!
//! 并发原语（ADR 0003）：`code` 是主键，唯一性由数据库拒绝——生成侧只有
//! 2^-40 量级的碰撞概率，撞上时把唯一冲突翻译成 `StoreError::Conflict`，
//! 调用方重试即可。撤销是一条 `update … set revoked_at = now()`，
//! **公开访问不缓存**，所以撤销后下一次读取就是 404。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// `share_links` 行。时间戳统一 `::text`，与其它仓储一致。
#[derive(Debug, Clone, FromRow)]
pub struct ShareLinkRow {
    pub code: String,
    pub workspace_id: Uuid,
    pub thread_id: Option<Uuid>,
    pub created_by: String,
    pub title: Option<String>,
    pub shared_at: String,
    pub revoked_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewShareLinkRow {
    pub code: String,
    pub workspace_id: Uuid,
    pub thread_id: Option<Uuid>,
    pub created_by: String,
    pub title: Option<String>,
}

/// `PATCH` 的字段语义与制品一致：`None` = 不改；`Some(None)` = 清空。
#[derive(Debug, Clone, Default)]
pub struct ShareLinkUpdateRow {
    pub title: Option<Option<String>>,
    /// `Some(true)` = 撤销（立即失效）；`Some(false)` = 恢复。
    pub revoked: Option<bool>,
}

const SHARE_LINK_COLUMNS: &str = "code, workspace_id, thread_id, created_by, title, \
     shared_at::text as shared_at, revoked_at::text as revoked_at, \
     created_at::text as created_at, updated_at::text as updated_at";

#[derive(Debug, Clone, Default)]
pub struct ShareLinkRepo;

impl ShareLinkRepo {
    /// 插入一条分享链接。`code` 冲突返回 `false`（调用方换一个码重试）。
    pub async fn create(pool: &PgPool, row: &NewShareLinkRow) -> Result<bool, sqlx::Error> {
        let inserted = sqlx::query(
            "insert into share_links (code, workspace_id, thread_id, created_by, title) \
             values ($1, $2, $3, $4, $5) on conflict (code) do nothing",
        )
        .bind(&row.code)
        .bind(row.workspace_id)
        .bind(row.thread_id)
        .bind(&row.created_by)
        .bind(&row.title)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(inserted > 0)
    }

    pub async fn get(pool: &PgPool, code: &str) -> Result<Option<ShareLinkRow>, sqlx::Error> {
        sqlx::query_as::<_, ShareLinkRow>(&format!(
            "select {SHARE_LINK_COLUMNS} from share_links where code = $1"
        ))
        .bind(code)
        .fetch_optional(pool)
        .await
    }

    /// 按线程取分享码。迁移 `0019` 的部分唯一索引保证一个线程最多一条。
    pub async fn get_by_thread(
        pool: &PgPool,
        thread_id: Uuid,
    ) -> Result<Option<ShareLinkRow>, sqlx::Error> {
        sqlx::query_as::<_, ShareLinkRow>(&format!(
            "select {SHARE_LINK_COLUMNS} from share_links where thread_id = $1"
        ))
        .bind(thread_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn list(
        pool: &PgPool,
        workspace_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ShareLinkRow>, sqlx::Error> {
        sqlx::query_as::<_, ShareLinkRow>(&format!(
            "select {SHARE_LINK_COLUMNS} from share_links where workspace_id = $1 \
             order by created_at desc limit $2"
        ))
        .bind(workspace_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 改 title / 撤销状态。`$3`/`$4` 是「本次是否要改」的开关，
    /// 这样 `null` 能表达「清空标题」，与省略字段区分开。
    pub async fn update(
        pool: &PgPool,
        code: &str,
        patch: &ShareLinkUpdateRow,
    ) -> Result<Option<ShareLinkRow>, sqlx::Error> {
        let (set_title, title) = match &patch.title {
            Some(value) => (true, value.as_deref()),
            None => (false, None),
        };
        sqlx::query_as::<_, ShareLinkRow>(&format!(
            "update share_links set \
                 title = case when $2 then $3 else title end, \
                 revoked_at = case \
                     when $4 and $5 then coalesce(revoked_at, now()) \
                     when $4 and not $5 then null \
                     else revoked_at end, \
                 updated_at = now() \
             where code = $1 \
             returning {SHARE_LINK_COLUMNS}"
        ))
        .bind(code)
        .bind(set_title)
        .bind(title)
        .bind(patch.revoked.is_some())
        .bind(patch.revoked.unwrap_or(false))
        .fetch_optional(pool)
        .await
    }
}

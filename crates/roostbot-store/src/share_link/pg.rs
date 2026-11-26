//! 分享链接存储的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! `code` 唯一性、`revoked_at` 的语义都在 SQL 里（见 `ShareLinkRepo`），
//! 这里不重复实现并发规则。

use async_trait::async_trait;
use roostbot_db::{NewShareLinkRow, ShareLinkRepo, ShareLinkRow, ShareLinkUpdateRow};
use sqlx::PgPool;
use uuid::Uuid;

use crate::StoreError;
use crate::share_link::{NewShareLink, ShareLink, ShareLinkPatch, ShareLinkStore};

#[derive(Debug, Clone)]
pub struct PgShareLinkStore {
    pool: PgPool,
}

impl PgShareLinkStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn link_from_row(row: ShareLinkRow) -> ShareLink {
    ShareLink {
        code: row.code,
        workspace_id: row.workspace_id,
        thread_id: row.thread_id,
        created_by: row.created_by,
        title: row.title,
        shared_at: row.shared_at,
        revoked_at: row.revoked_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[async_trait]
impl ShareLinkStore for PgShareLinkStore {
    async fn create(&self, link: NewShareLink) -> Result<ShareLink, StoreError> {
        let row = NewShareLinkRow {
            code: link.code,
            workspace_id: link.workspace_id,
            thread_id: link.thread_id,
            created_by: link.created_by,
            title: link.title,
        };
        let inserted = ShareLinkRepo::create(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))?;
        if !inserted {
            return Err(StoreError::Conflict(format!("分享码已存在: {}", row.code)));
        }
        ShareLinkRepo::get(&self.pool, &row.code)
            .await
            .map_err(|err| db_error(&err))?
            .map(link_from_row)
            // 刚插入就读不到只可能是并发删除：当成冲突让调用方重试。
            .ok_or_else(|| StoreError::Conflict("分享链接刚建就被删".to_owned()))
    }

    async fn get(&self, code: &str) -> Result<Option<ShareLink>, StoreError> {
        Ok(ShareLinkRepo::get(&self.pool, code)
            .await
            .map_err(|err| db_error(&err))?
            .map(link_from_row))
    }

    async fn get_by_thread(&self, thread_id: Uuid) -> Result<Option<ShareLink>, StoreError> {
        Ok(ShareLinkRepo::get_by_thread(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(link_from_row))
    }

    async fn list(&self, workspace_id: Uuid, limit: usize) -> Result<Vec<ShareLink>, StoreError> {
        let rows = ShareLinkRepo::list(&self.pool, workspace_id, limit)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(link_from_row).collect())
    }

    async fn update(
        &self,
        code: &str,
        patch: ShareLinkPatch,
    ) -> Result<Option<ShareLink>, StoreError> {
        let row = ShareLinkUpdateRow {
            title: patch.title,
            revoked: patch.revoked,
        };
        Ok(ShareLinkRepo::update(&self.pool, code, &row)
            .await
            .map_err(|err| db_error(&err))?
            .map(link_from_row))
    }
}

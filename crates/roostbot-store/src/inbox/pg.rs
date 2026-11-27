//! 收件箱的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 并发规则全在 SQL 里（单条 `update … where status = 'pending' … returning`
//! 与两个部分索引，见 `roostbot-db::InboxRepo` 与迁移 0032）；这里不重复实现。

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::{ItemId, RunId, ThreadId};
use roostbot_db::{InboxRepo, InboxRow, NewInboxRow};
use sqlx::PgPool;

use super::{InboxItem, InboxKind, InboxStatus, InboxStore, NewInboxItem};
use crate::StoreError;

#[derive(Debug, Clone)]
pub struct PgInboxStore {
    pool: PgPool,
}

impl PgInboxStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn stamp(value: chrono::DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn item_from_row(row: InboxRow) -> Result<InboxItem, StoreError> {
    let kind = InboxKind::parse(&row.kind)
        .ok_or_else(|| StoreError::Unavailable(format!("thread_inbox.kind 非法: {}", row.kind)))?;
    let status = InboxStatus::parse(&row.status).ok_or_else(|| {
        StoreError::Unavailable(format!("thread_inbox.status 非法: {}", row.status))
    })?;
    Ok(InboxItem {
        id: ItemId::from_uuid(row.id),
        thread_id: ThreadId::from_uuid(row.thread_id),
        user_id: row.user_id,
        run_id: row.run_id.map(RunId::from_uuid),
        kind,
        content: row.content,
        attachments: Vec::new(),
        status,
        idempotency_key: row.idempotency_key,
        created_at: stamp(row.created_at),
        claimed_at: row.claimed_at.map(stamp),
    })
}

#[async_trait]
impl InboxStore for PgInboxStore {
    async fn append(&self, new: NewInboxItem<'_>) -> Result<InboxItem, StoreError> {
        let attachments = serde_json::Value::Array(new.attachments.to_vec());
        let row = NewInboxRow {
            id: new.id.as_uuid(),
            thread_id: new.thread_id.as_uuid(),
            user_id: new.user_id,
            run_id: new.run_id.map(|run| run.as_uuid()),
            kind: new.kind.as_str(),
            content: new.content,
            attachments: &attachments,
            idempotency_key: new.idempotency_key,
        };
        InboxRepo::append(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))
            .and_then(item_from_row)
    }

    async fn claim_steering(&self, run_id: RunId) -> Result<Vec<InboxItem>, StoreError> {
        let rows = InboxRepo::claim_steering(&self.pool, run_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(item_from_row).collect()
    }

    async fn claim_next_queued(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<InboxItem>, StoreError> {
        let row = InboxRepo::claim_next_queued(&self.pool, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        row.map(item_from_row).transpose()
    }

    async fn cancel(&self, thread_id: ThreadId, id: ItemId) -> Result<bool, StoreError> {
        InboxRepo::cancel(&self.pool, thread_id.as_uuid(), id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn deliver(&self, id: ItemId) -> Result<bool, StoreError> {
        InboxRepo::deliver(&self.pool, id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn requeue(&self, id: ItemId) -> Result<bool, StoreError> {
        InboxRepo::requeue(&self.pool, id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn list_pending(&self, thread_id: ThreadId) -> Result<Vec<InboxItem>, StoreError> {
        let rows = InboxRepo::list_pending(&self.pool, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(item_from_row).collect()
    }
}

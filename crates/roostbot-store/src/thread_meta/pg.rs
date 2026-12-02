//! 线程元数据的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! `for update skip locked`、`on conflict`、唯一主键都在 SQL 里（见
//! `roostbot-db::ThreadMetaRepo`），这里不重复实现并发规则。

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_core::ThreadId;
use roostbot_db::{NewFeedbackRow, NewWakeupRow, ThreadMetaRepo};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Feedback, NewFeedback, NewWakeup, ThreadMetaStore, ThreadMetaStoreError, Wakeup, WakeupStatus,
};

#[derive(Debug, Clone)]
pub struct PgThreadMetaStore {
    pool: PgPool,
}

impl PgThreadMetaStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> ThreadMetaStoreError {
    ThreadMetaStoreError::unavailable(err)
}

fn feedback_from_row(row: roostbot_db::FeedbackRow) -> Feedback {
    Feedback {
        thread_id: ThreadId::from_uuid(row.thread_id),
        user_id: row.user_id,
        rating: row.rating,
        comment: row.comment,
        item_id: row.item_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn wakeup_from_row(row: roostbot_db::WakeupRow) -> Result<Wakeup, ThreadMetaStoreError> {
    Ok(Wakeup {
        id: row.id,
        thread_id: ThreadId::from_uuid(row.thread_id),
        user_id: row.user_id,
        fire_at: row.fire_at,
        prompt: row.prompt,
        status: WakeupStatus::parse(&row.status).ok_or_else(|| {
            ThreadMetaStoreError::Unavailable(format!("未知唤醒状态: {}", row.status))
        })?,
        created_at: row.created_at,
    })
}

#[async_trait]
impl ThreadMetaStore for PgThreadMetaStore {
    async fn feedback(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Option<Feedback>, ThreadMetaStoreError> {
        Ok(
            ThreadMetaRepo::feedback_get(&self.pool, thread_id.as_uuid(), user_id)
                .await
                .map_err(|err| db_error(&err))?
                .map(feedback_from_row),
        )
    }

    async fn set_feedback(&self, feedback: NewFeedback) -> Result<Feedback, ThreadMetaStoreError> {
        let row = NewFeedbackRow {
            thread_id: feedback.thread_id.as_uuid(),
            user_id: feedback.user_id,
            rating: feedback.rating,
            comment: feedback.comment,
            item_id: feedback.item_id,
        };
        ThreadMetaRepo::feedback_upsert(&self.pool, &row)
            .await
            .map(feedback_from_row)
            .map_err(|err| db_error(&err))
    }

    async fn delete_feedback(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<bool, ThreadMetaStoreError> {
        ThreadMetaRepo::feedback_delete(&self.pool, thread_id.as_uuid(), user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn seen(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Option<u64>, ThreadMetaStoreError> {
        let seq = ThreadMetaRepo::seen_get(&self.pool, thread_id.as_uuid(), user_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(seq.map(|seq| u64::try_from(seq).unwrap_or(0)))
    }

    async fn set_seen(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        last_seen_item_seq: u64,
    ) -> Result<(), ThreadMetaStoreError> {
        let seq = i64::try_from(last_seen_item_seq).unwrap_or(i64::MAX);
        ThreadMetaRepo::seen_set(&self.pool, thread_id.as_uuid(), user_id, seq)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn arm_wakeup(&self, wakeup: NewWakeup) -> Result<Wakeup, ThreadMetaStoreError> {
        let row = NewWakeupRow {
            id: wakeup.id,
            thread_id: wakeup.thread_id.as_uuid(),
            user_id: wakeup.user_id,
            fire_at: wakeup.fire_at,
            prompt: wakeup.prompt,
        };
        ThreadMetaRepo::wakeup_insert(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))
            .and_then(wakeup_from_row)
    }

    async fn list_wakeups(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<Wakeup>, ThreadMetaStoreError> {
        let rows = ThreadMetaRepo::wakeup_list(&self.pool, thread_id.as_uuid(), user_id)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(wakeup_from_row).collect()
    }

    async fn cancel_wakeups(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        ids: Option<&[Uuid]>,
        all: bool,
    ) -> Result<u64, ThreadMetaStoreError> {
        ThreadMetaRepo::wakeup_cancel(&self.pool, thread_id.as_uuid(), user_id, ids, all)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn claim_due_wakeups(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Wakeup>, ThreadMetaStoreError> {
        let rows = ThreadMetaRepo::wakeup_claim_due(&self.pool, now, limit)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(wakeup_from_row).collect()
    }

    async fn market_watch(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<String>, ThreadMetaStoreError> {
        Ok(
            ThreadMetaRepo::market_watch_get(&self.pool, thread_id.as_uuid(), user_id)
                .await
                .map_err(|err| db_error(&err))?
                .unwrap_or_default(),
        )
    }

    async fn set_market_watch(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        symbols: &[String],
    ) -> Result<(), ThreadMetaStoreError> {
        ThreadMetaRepo::market_watch_set(&self.pool, thread_id.as_uuid(), user_id, symbols)
            .await
            .map_err(|err| db_error(&err))
    }
}

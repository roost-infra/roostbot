//! Postgres 实现：SQL 全在 `roostbot_db::InsightRepo`，这里只做类型转换与错误翻译。

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_db::{
    ClaimOutcome as DbClaim, InsightCompletion as DbCompletion, InsightRepo, InsightRow,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ClaimOutcome, InsightCompletion, InsightRecord, InsightStore, InsightStoreError};

#[derive(Debug, Clone)]
pub struct PgInsightStore {
    pool: PgPool,
}

impl PgInsightStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn unavailable(err: &sqlx::Error) -> InsightStoreError {
    InsightStoreError::Unavailable(err.to_string())
}

fn record(row: InsightRow) -> InsightRecord {
    InsightRecord {
        id: row.id.to_string(),
        user_id: row.user_id,
        kind: row.kind,
        generation_key: row.generation_key,
        status: row.status,
        headline: row.headline,
        summary: row.summary,
        topics: row.topics,
        content: row.content,
        sources: row.sources,
        model: row.model,
        error: row.error,
        created_at: row.created_at,
        completed_at: row.completed_at,
    }
}

#[async_trait]
impl InsightStore for PgInsightStore {
    async fn claim(
        &self,
        user_id: &str,
        kind: &str,
        generation_key: &str,
        stale_before: DateTime<Utc>,
    ) -> Result<ClaimOutcome, InsightStoreError> {
        let outcome = InsightRepo::claim(
            &self.pool,
            Uuid::now_v7(),
            user_id,
            kind,
            generation_key,
            stale_before,
        )
        .await
        .map_err(|err| unavailable(&err))?;
        Ok(match outcome {
            DbClaim::Claimed(row) => ClaimOutcome::Claimed(record(row)),
            DbClaim::Completed(row) => ClaimOutcome::Completed(record(row)),
            DbClaim::InProgress(row) => ClaimOutcome::InProgress(record(row)),
        })
    }

    async fn complete(
        &self,
        id: &str,
        completion: InsightCompletion,
    ) -> Result<InsightRecord, InsightStoreError> {
        let id = Uuid::parse_str(id)
            .map_err(|_| InsightStoreError::Conflict("洞察 id 非法".to_owned()))?;
        let completion = DbCompletion {
            headline: completion.headline,
            summary: completion.summary,
            topics: completion.topics,
            content: completion.content,
            sources: completion.sources,
            model: completion.model,
        };
        InsightRepo::complete(&self.pool, id, &completion)
            .await
            .map_err(|err| unavailable(&err))?
            .map(record)
            .ok_or_else(|| InsightStoreError::Conflict("洞察不在生成状态".to_owned()))
    }

    async fn fail(&self, id: &str, error: &str) -> Result<(), InsightStoreError> {
        let Ok(id) = Uuid::parse_str(id) else {
            return Ok(());
        };
        InsightRepo::fail(&self.pool, id, error)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn get(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<Option<InsightRecord>, InsightStoreError> {
        let Ok(id) = Uuid::parse_str(id) else {
            return Ok(None);
        };
        InsightRepo::get(&self.pool, user_id, id)
            .await
            .map(|row| row.map(record))
            .map_err(|err| unavailable(&err))
    }

    async fn list_since(
        &self,
        user_id: &str,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<InsightRecord>, InsightStoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        InsightRepo::list_since(&self.pool, user_id, since, limit)
            .await
            .map(|rows| rows.into_iter().map(record).collect())
            .map_err(|err| unavailable(&err))
    }
}

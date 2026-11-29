//! 内存实现：契约测试与无数据库部署用。

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use uuid::Uuid;

use super::{
    ClaimOutcome, InsightCompletion, InsightRecord, InsightStore, InsightStoreError,
    STATUS_COMPLETED, STATUS_FAILED, STATUS_GENERATING,
};

#[derive(Debug, Default)]
pub struct MemoryInsightStore {
    rows: Mutex<Vec<InsightRecord>>,
}

impl MemoryInsightStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn new_id() -> String {
    Uuid::now_v7().to_string()
}

#[async_trait]
impl InsightStore for MemoryInsightStore {
    async fn claim(
        &self,
        user_id: &str,
        kind: &str,
        generation_key: &str,
        stale_before: chrono::DateTime<Utc>,
    ) -> Result<ClaimOutcome, InsightStoreError> {
        let mut rows = self.rows.lock().expect("洞察存储锁未被毒化");
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.user_id == user_id && row.generation_key == generation_key)
        {
            if row.status == STATUS_COMPLETED {
                return Ok(ClaimOutcome::Completed(row.clone()));
            }
            if row.status == STATUS_GENERATING && row.created_at > stale_before {
                return Ok(ClaimOutcome::InProgress(row.clone()));
            }
            STATUS_GENERATING.clone_into(&mut row.status);
            row.error = None;
            row.completed_at = None;
            row.created_at = Utc::now();
            return Ok(ClaimOutcome::Claimed(row.clone()));
        }

        let row = InsightRecord {
            id: new_id(),
            user_id: user_id.to_owned(),
            kind: kind.to_owned(),
            generation_key: generation_key.to_owned(),
            status: STATUS_GENERATING.to_owned(),
            headline: String::new(),
            summary: String::new(),
            topics: serde_json::json!([]),
            content: serde_json::json!([]),
            sources: serde_json::json!([]),
            model: None,
            error: None,
            created_at: Utc::now(),
            completed_at: None,
        };
        rows.push(row.clone());
        Ok(ClaimOutcome::Claimed(row))
    }

    async fn complete(
        &self,
        id: &str,
        completion: InsightCompletion,
    ) -> Result<InsightRecord, InsightStoreError> {
        let mut rows = self.rows.lock().expect("洞察存储锁未被毒化");
        let row = rows
            .iter_mut()
            .find(|row| row.id == id && row.status == STATUS_GENERATING)
            .ok_or_else(|| InsightStoreError::Conflict("洞察不在生成状态".to_owned()))?;
        STATUS_COMPLETED.clone_into(&mut row.status);
        row.headline = completion.headline;
        row.summary = completion.summary;
        row.topics = completion.topics;
        row.content = completion.content;
        row.sources = completion.sources;
        row.model = completion.model;
        row.error = None;
        row.completed_at = Some(Utc::now());
        Ok(row.clone())
    }

    async fn fail(&self, id: &str, error: &str) -> Result<(), InsightStoreError> {
        let mut rows = self.rows.lock().expect("洞察存储锁未被毒化");
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.id == id && row.status == STATUS_GENERATING)
        {
            STATUS_FAILED.clone_into(&mut row.status);
            row.error = Some(error.to_owned());
        }
        Ok(())
    }

    async fn get(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<Option<InsightRecord>, InsightStoreError> {
        let rows = self.rows.lock().expect("洞察存储锁未被毒化");
        Ok(rows
            .iter()
            .find(|row| row.user_id == user_id && row.id == id)
            .cloned())
    }

    async fn list_since(
        &self,
        user_id: &str,
        since: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<InsightRecord>, InsightStoreError> {
        let rows = self.rows.lock().expect("洞察存储锁未被毒化");
        let mut result: Vec<InsightRecord> = rows
            .iter()
            .filter(|row| {
                row.user_id == user_id && row.status == STATUS_COMPLETED && row.created_at >= since
            })
            .cloned()
            .collect();
        result.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        result.truncate(limit);
        Ok(result)
    }
}

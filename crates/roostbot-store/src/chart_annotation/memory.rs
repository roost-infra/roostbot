//! 内存实现：无数据库 / 契约测试用。排序与 PG 实现保持一致。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use uuid::Uuid;

use crate::StoreError;
use crate::chart_annotation::{ChartAnnotation, ChartAnnotationStore};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Default)]
pub struct MemoryChartAnnotationStore {
    inner: Mutex<HashMap<Uuid, ChartAnnotation>>,
}

impl MemoryChartAnnotationStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ChartAnnotationStore for MemoryChartAnnotationStore {
    async fn upsert(&self, annotation: ChartAnnotation) -> Result<ChartAnnotation, StoreError> {
        let mut inner = self.inner.lock().expect("图表标注存储锁未被毒化");
        let timestamp = now();
        if let Some(existing) = inner.get_mut(&annotation.annotation_id) {
            if existing.workspace_id != annotation.workspace_id {
                // 主键跨工作区撞车在 PG 里也不会发生（uuid 全局唯一）；内存实现
                // 明确拒绝，别让两家的行为漂移。
                return Err(StoreError::Conflict(
                    "annotation_id 已属于另一个工作区".to_owned(),
                ));
            }
            existing.chart_id = annotation.chart_id;
            existing.symbol = annotation.symbol;
            existing.timeframe = annotation.timeframe;
            existing.payload = annotation.payload;
            existing.updated_at = timestamp;
            return Ok(existing.clone());
        }
        let stored = ChartAnnotation {
            created_at: timestamp.clone(),
            updated_at: timestamp,
            ..annotation
        };
        inner.insert(stored.annotation_id, stored.clone());
        Ok(stored)
    }

    async fn list_for_chart(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
    ) -> Result<Vec<ChartAnnotation>, StoreError> {
        let inner = self.inner.lock().expect("图表标注存储锁未被毒化");
        let mut found: Vec<ChartAnnotation> = inner
            .values()
            .filter(|item| item.workspace_id == workspace_id && item.chart_id == chart_id)
            .cloned()
            .collect();
        sort_by_chart(&mut found);
        Ok(found)
    }

    async fn list_for_workspace(
        &self,
        workspace_id: WorkspaceId,
        symbol: Option<&str>,
    ) -> Result<Vec<ChartAnnotation>, StoreError> {
        let inner = self.inner.lock().expect("图表标注存储锁未被毒化");
        let mut found: Vec<ChartAnnotation> = inner
            .values()
            .filter(|item| {
                item.workspace_id == workspace_id
                    && symbol.is_none_or(|symbol| item.symbol == symbol)
            })
            .cloned()
            .collect();
        sort_by_chart(&mut found);
        Ok(found)
    }

    async fn remove(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
        ids: &[Uuid],
    ) -> Result<u64, StoreError> {
        let mut inner = self.inner.lock().expect("图表标注存储锁未被毒化");
        let before = inner.len();
        inner.retain(|id, item| {
            !(ids.contains(id) && item.workspace_id == workspace_id && item.chart_id == chart_id)
        });
        Ok(u64::try_from(before - inner.len()).unwrap_or(u64::MAX))
    }

    async fn clear(&self, workspace_id: WorkspaceId, chart_id: &str) -> Result<u64, StoreError> {
        let mut inner = self.inner.lock().expect("图表标注存储锁未被毒化");
        let before = inner.len();
        inner.retain(|_, item| !(item.workspace_id == workspace_id && item.chart_id == chart_id));
        Ok(u64::try_from(before - inner.len()).unwrap_or(u64::MAX))
    }
}

fn sort_by_chart(items: &mut [ChartAnnotation]) {
    items.sort_by(|left, right| {
        left.chart_id
            .cmp(&right.chart_id)
            .then_with(|| left.created_at.cmp(&right.created_at))
            .then_with(|| left.annotation_id.cmp(&right.annotation_id))
    });
}

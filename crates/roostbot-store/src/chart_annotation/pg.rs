//! Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! upsert / 归属过滤 / 排序都由 SQL 保证，这里不重复实现并发规则。

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_db::{ChartAnnotationRepo, ChartAnnotationRow, NewChartAnnotationRow};
use sqlx::PgPool;
use uuid::Uuid;

use crate::StoreError;
use crate::chart_annotation::{ChartAnnotation, ChartAnnotationStore};

#[derive(Debug, Clone)]
pub struct PgChartAnnotationStore {
    pool: PgPool,
}

impl PgChartAnnotationStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn from_row(row: ChartAnnotationRow) -> ChartAnnotation {
    ChartAnnotation {
        annotation_id: row.annotation_id,
        workspace_id: WorkspaceId::from_uuid(row.workspace_id),
        chart_id: row.chart_id,
        symbol: row.symbol,
        timeframe: row.timeframe,
        payload: row.payload.0,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[async_trait]
impl ChartAnnotationStore for PgChartAnnotationStore {
    async fn upsert(&self, annotation: ChartAnnotation) -> Result<ChartAnnotation, StoreError> {
        let new = NewChartAnnotationRow {
            annotation_id: annotation.annotation_id,
            workspace_id: annotation.workspace_id.as_uuid(),
            chart_id: &annotation.chart_id,
            symbol: &annotation.symbol,
            timeframe: &annotation.timeframe,
            payload: &annotation.payload,
        };
        let row = ChartAnnotationRepo::upsert(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(from_row(row))
    }

    async fn list_for_chart(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
    ) -> Result<Vec<ChartAnnotation>, StoreError> {
        let rows = ChartAnnotationRepo::list_by_chart(&self.pool, workspace_id.as_uuid(), chart_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    async fn list_for_workspace(
        &self,
        workspace_id: WorkspaceId,
        symbol: Option<&str>,
    ) -> Result<Vec<ChartAnnotation>, StoreError> {
        let rows =
            ChartAnnotationRepo::list_by_workspace(&self.pool, workspace_id.as_uuid(), symbol)
                .await
                .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    async fn remove(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
        ids: &[Uuid],
    ) -> Result<u64, StoreError> {
        ChartAnnotationRepo::remove(&self.pool, workspace_id.as_uuid(), chart_id, ids)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn clear(&self, workspace_id: WorkspaceId, chart_id: &str) -> Result<u64, StoreError> {
        ChartAnnotationRepo::clear(&self.pool, workspace_id.as_uuid(), chart_id)
            .await
            .map_err(|err| db_error(&err))
    }
}

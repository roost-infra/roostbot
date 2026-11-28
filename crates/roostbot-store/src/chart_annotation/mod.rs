//! 图表标注的存储中立层。
//!
//! 一条标注属于 `(workspace_id, chart_id)`，`chart_id = "{SYMBOL}:{timeframe}"`。
//! 同一张图可以有多条标注；`payload` 是完整的可渲染标注（与前端
//! `StoredAnnotation` 同形），`symbol` / `timeframe` 是归组用的冗余列。
//!
//! 权限与 HTTP 状态码不在这里：跨工作区一律查不到 / 删不掉，归属校验由
//! API 的 `workspace_for` 与工具适配层负责。
//!
//! 两个实现：[`MemoryChartAnnotationStore`]（无数据库 / 测试）与
//! [`PgChartAnnotationStore`]（迁移 `0040_chart_annotations.sql`）。

pub mod memory;
pub mod pg;

pub use memory::MemoryChartAnnotationStore;
pub use pg::PgChartAnnotationStore;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use serde_json::Value;
use uuid::Uuid;

use crate::StoreError;

/// 一条图表标注。
#[derive(Debug, Clone, PartialEq)]
pub struct ChartAnnotation {
    /// 标注 id（前端 `StoredAnnotation.annotation_id`，也是 SSE remove 的 id）。
    pub annotation_id: Uuid,
    pub workspace_id: WorkspaceId,
    /// `{SYMBOL}:{timeframe}`（大写）。
    pub chart_id: String,
    /// 标的（大写）。
    pub symbol: String,
    /// 图表周期（`1min` / `1day` / …）。
    pub timeframe: String,
    /// 完整标注 JSON（与前端 `StoredAnnotation` 同形）。
    pub payload: Value,
    /// RFC 3339（UTC，毫秒）。
    pub created_at: String,
    /// RFC 3339（UTC，毫秒）。
    pub updated_at: String,
}

#[async_trait]
pub trait ChartAnnotationStore: Send + Sync + std::fmt::Debug {
    /// 按 `annotation_id` upsert：同一 id 重画是覆盖，不新增行。
    async fn upsert(&self, annotation: ChartAnnotation) -> Result<ChartAnnotation, StoreError>;

    /// 一张图上的全部标注（按落库先后）。
    async fn list_for_chart(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
    ) -> Result<Vec<ChartAnnotation>, StoreError>;

    /// 一个工作区的标注；`symbol` 非空时只回该标的的全部 timeframe。
    /// 排序固定 `chart_id, created_at`（列表分组直接可用）。
    async fn list_for_workspace(
        &self,
        workspace_id: WorkspaceId,
        symbol: Option<&str>,
    ) -> Result<Vec<ChartAnnotation>, StoreError>;

    /// 删除一张图上的指定标注，返回删除行数。
    async fn remove(
        &self,
        workspace_id: WorkspaceId,
        chart_id: &str,
        ids: &[Uuid],
    ) -> Result<u64, StoreError>;

    /// 清空一张图，返回删除行数。
    async fn clear(&self, workspace_id: WorkspaceId, chart_id: &str) -> Result<u64, StoreError>;
}

#[cfg(test)]
mod tests {
    use roostbot_core::WorkspaceId;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    fn workspace() -> WorkspaceId {
        WorkspaceId::now()
    }

    fn annotation(
        workspace_id: WorkspaceId,
        chart_id: &str,
        symbol: &str,
        timeframe: &str,
        payload: Value,
    ) -> ChartAnnotation {
        ChartAnnotation {
            annotation_id: Uuid::now_v7(),
            workspace_id,
            chart_id: chart_id.to_owned(),
            symbol: symbol.to_owned(),
            timeframe: timeframe.to_owned(),
            payload,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    async fn store() -> MemoryChartAnnotationStore {
        MemoryChartAnnotationStore::new()
    }

    #[tokio::test]
    async fn upsert_then_list_for_chart_round_trips_the_payload() {
        let store = store().await;
        let ws = workspace();
        let saved = store
            .upsert(annotation(
                ws,
                "GOOGL:1day",
                "GOOGL",
                "1day",
                json!({"type": "text"}),
            ))
            .await
            .expect("写入");
        assert!(!saved.created_at.is_empty());
        assert_eq!(saved.updated_at, saved.created_at);

        let rows = store.list_for_chart(ws, "GOOGL:1day").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].payload, json!({"type": "text"}));
    }

    #[tokio::test]
    async fn upsert_with_same_id_overwrites_instead_of_duplicating() {
        let store = store().await;
        let ws = workspace();
        let mut row = annotation(ws, "GOOGL:1day", "GOOGL", "1day", json!({"v": 1}));
        let id = row.annotation_id;
        store.upsert(row.clone()).await.unwrap();
        row.payload = json!({"v": 2});
        store.upsert(row.clone()).await.unwrap();

        let rows = store.list_for_chart(ws, "GOOGL:1day").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].annotation_id, id);
        assert_eq!(rows[0].payload, json!({"v": 2}));
    }

    #[tokio::test]
    async fn list_for_workspace_filters_by_symbol_and_sorts_by_chart() {
        let store = store().await;
        let ws = workspace();
        store
            .upsert(annotation(ws, "NVDA:1day", "NVDA", "1day", json!({})))
            .await
            .unwrap();
        store
            .upsert(annotation(ws, "GOOGL:1hour", "GOOGL", "1hour", json!({})))
            .await
            .unwrap();
        store
            .upsert(annotation(ws, "GOOGL:1day", "GOOGL", "1day", json!({})))
            .await
            .unwrap();

        let all = store.list_for_workspace(ws, None).await.unwrap();
        assert_eq!(
            all.iter()
                .map(|row| row.chart_id.as_str())
                .collect::<Vec<_>>(),
            ["GOOGL:1day", "GOOGL:1hour", "NVDA:1day"]
        );
        let googl = store.list_for_workspace(ws, Some("GOOGL")).await.unwrap();
        assert_eq!(googl.len(), 2);
        assert!(googl.iter().all(|row| row.symbol == "GOOGL"));
    }

    #[tokio::test]
    async fn remove_only_touches_the_named_chart_and_workspace() {
        let store = store().await;
        let mine = workspace();
        let other = workspace();
        let keep = annotation(mine, "GOOGL:1day", "GOOGL", "1day", json!({}));
        let keep_id = keep.annotation_id;
        store.upsert(keep).await.unwrap();
        let drop = annotation(mine, "GOOGL:1day", "GOOGL", "1day", json!({}));
        let drop_id = drop.annotation_id;
        store.upsert(drop).await.unwrap();
        // 同 id 在另一个工作区不存在：删不到别人的行。
        let foreign = annotation(other, "GOOGL:1day", "GOOGL", "1day", json!({}));
        store.upsert(foreign.clone()).await.unwrap();
        assert!(store.remove(other, "GOOGL:1day", &[keep_id]).await.unwrap() == 0);
        assert_eq!(
            store.remove(mine, "GOOGL:1day", &[drop_id]).await.unwrap(),
            1
        );
        let rows = store.list_for_chart(mine, "GOOGL:1day").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].annotation_id, keep_id);
        assert_eq!(
            store
                .list_for_chart(other, "GOOGL:1day")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn clear_empties_only_one_chart() {
        let store = store().await;
        let ws = workspace();
        store
            .upsert(annotation(ws, "GOOGL:1day", "GOOGL", "1day", json!({})))
            .await
            .unwrap();
        store
            .upsert(annotation(ws, "GOOGL:1hour", "GOOGL", "1hour", json!({})))
            .await
            .unwrap();
        assert_eq!(store.clear(ws, "GOOGL:1day").await.unwrap(), 1);
        assert!(
            store
                .list_for_chart(ws, "GOOGL:1day")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.list_for_chart(ws, "GOOGL:1hour").await.unwrap().len(),
            1
        );
    }
}

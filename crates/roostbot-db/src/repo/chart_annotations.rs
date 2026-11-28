//! 图表标注仓储（迁移 `0040_chart_annotations.sql`）。
//!
//! 一个图表实例是 `(workspace_id, chart_id)`，`chart_id = "{SYMBOL}:{timeframe}"`；
//! 同一张图上可以有多条标注，每条一行，主键 `annotation_id`。
//!
//! 并发不变量：
//! - 写入按主键 `annotation_id` upsert（同一 id 重画 = 覆盖，不新增行）；
//! - 删除 / 清空都带 `workspace_id + chart_id` 限定，跨工作区的 id 删不掉；
//! - 列表固定 `order by chart_id, created_at`（同一图表内按落库先后）。
//!
//! 时间列与其它仓储一致，由 SQL 产出 RFC 3339（UTC，毫秒）字符串。

use serde_json::Value;
use sqlx::types::Json;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 一条图表标注（含归组用的 symbol / timeframe 冗余列）。
#[derive(Debug, Clone, FromRow)]
pub struct ChartAnnotationRow {
    pub annotation_id: Uuid,
    pub workspace_id: Uuid,
    pub chart_id: String,
    pub symbol: String,
    pub timeframe: String,
    pub payload: Json<Value>,
    pub created_at: String,
    pub updated_at: String,
}

/// 写入一条标注的绑定值（`annotation_id` 由调用方生成）。
#[derive(Debug, Clone)]
pub struct NewChartAnnotationRow<'a> {
    pub annotation_id: Uuid,
    pub workspace_id: Uuid,
    pub chart_id: &'a str,
    pub symbol: &'a str,
    pub timeframe: &'a str,
    pub payload: &'a Value,
}

const COLUMNS: &str = "annotation_id, workspace_id, chart_id, symbol, timeframe, payload, \
     to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
     to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, Clone, Default)]
pub struct ChartAnnotationRepo;

impl ChartAnnotationRepo {
    /// 按主键 upsert；重复 id 覆盖 payload / 更新 `updated_at`。
    pub async fn upsert(
        pool: &PgPool,
        new: &NewChartAnnotationRow<'_>,
    ) -> Result<ChartAnnotationRow, sqlx::Error> {
        sqlx::query_as::<_, ChartAnnotationRow>(&format!(
            "insert into chart_annotations \
               (annotation_id, workspace_id, chart_id, symbol, timeframe, payload) \
             values ($1, $2, $3, $4, $5, $6) \
             on conflict (annotation_id) do update \
               set chart_id = excluded.chart_id, \
                   symbol = excluded.symbol, \
                   timeframe = excluded.timeframe, \
                   payload = excluded.payload, \
                   updated_at = now() \
             returning {COLUMNS}"
        ))
        .bind(new.annotation_id)
        .bind(new.workspace_id)
        .bind(new.chart_id)
        .bind(new.symbol)
        .bind(new.timeframe)
        .bind(Json(new.payload.clone()))
        .fetch_one(pool)
        .await
    }

    /// 一张图上的全部标注，按落库先后。
    pub async fn list_by_chart(
        pool: &PgPool,
        workspace_id: Uuid,
        chart_id: &str,
    ) -> Result<Vec<ChartAnnotationRow>, sqlx::Error> {
        sqlx::query_as::<_, ChartAnnotationRow>(&format!(
            "select {COLUMNS} from chart_annotations \
             where workspace_id = $1 and chart_id = $2 \
             order by created_at asc, annotation_id asc"
        ))
        .bind(workspace_id)
        .bind(chart_id)
        .fetch_all(pool)
        .await
    }

    /// 一个工作区的标注；给了 symbol 时只回该标的的全部 timeframe。
    pub async fn list_by_workspace(
        pool: &PgPool,
        workspace_id: Uuid,
        symbol: Option<&str>,
    ) -> Result<Vec<ChartAnnotationRow>, sqlx::Error> {
        match symbol {
            Some(symbol) => {
                sqlx::query_as::<_, ChartAnnotationRow>(&format!(
                    "select {COLUMNS} from chart_annotations \
                     where workspace_id = $1 and symbol = $2 \
                     order by chart_id asc, created_at asc, annotation_id asc"
                ))
                .bind(workspace_id)
                .bind(symbol)
                .fetch_all(pool)
                .await
            }
            None => {
                sqlx::query_as::<_, ChartAnnotationRow>(&format!(
                    "select {COLUMNS} from chart_annotations \
                     where workspace_id = $1 \
                     order by chart_id asc, created_at asc, annotation_id asc"
                ))
                .bind(workspace_id)
                .fetch_all(pool)
                .await
            }
        }
    }

    /// 删除一张图上的指定标注；返回删除行数。
    pub async fn remove(
        pool: &PgPool,
        workspace_id: Uuid,
        chart_id: &str,
        ids: &[Uuid],
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "delete from chart_annotations \
             where workspace_id = $1 and chart_id = $2 and annotation_id = any($3)",
        )
        .bind(workspace_id)
        .bind(chart_id)
        .bind(ids)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// 清空一张图；返回删除行数。
    pub async fn clear(
        pool: &PgPool,
        workspace_id: Uuid,
        chart_id: &str,
    ) -> Result<u64, sqlx::Error> {
        let result =
            sqlx::query("delete from chart_annotations where workspace_id = $1 and chart_id = $2")
                .bind(workspace_id)
                .bind(chart_id)
                .execute(pool)
                .await?;
        Ok(result.rows_affected())
    }
}

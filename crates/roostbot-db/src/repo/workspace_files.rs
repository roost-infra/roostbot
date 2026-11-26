//! 工作区文件进阶能力的仓储：分片上传、文件授权、图表批注、工作区事件。
//!
//! 对应迁移 `0020_workspace_files.sql`。三条并发不变量写在 SQL 里：
//! - `claim_complete` / `finish_upload` 用 `status` 做 CAS，`complete` 只会有一个赢家；
//! - `set_part` 用 `parts || jsonb_build_object(...)` 一次原子完成"按 part 号覆盖"；
//! - `chart_annotations` 走 `on conflict (workspace_id, chart_id)`，唯一索引是权威。
//!
//! 时间列与其它仓储一致，统一由 SQL 产出 RFC 3339（UTC，毫秒）字符串。

use sqlx::types::Json;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct FileUploadRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: String,
    pub size_bytes: i64,
    pub part_size: i32,
    pub parts: Json<serde_json::Value>,
    pub status: String,
    pub sha256: Option<String>,
    pub completed_bytes: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewFileUploadRow<'a> {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: &'a str,
    pub size_bytes: i64,
    pub part_size: i32,
}

#[derive(Debug, Clone, FromRow)]
pub struct FileGrantRow {
    pub token: String,
    pub workspace_id: Uuid,
    pub path: String,
    pub expires_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct ChartAnnotationRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub chart_id: String,
    pub payload: Json<serde_json::Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceEventRow {
    pub id: i64,
    pub workspace_id: Uuid,
    pub kind: String,
    pub payload: Json<serde_json::Value>,
    pub created_at: String,
}

const TIMESTAMP: &str =
    "to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at";
const TIMESTAMP_UPDATED: &str =
    "to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, Clone, Default)]
pub struct WorkspaceFilesRepo;

impl WorkspaceFilesRepo {
    pub async fn create_upload(
        pool: &PgPool,
        new: &NewFileUploadRow<'_>,
    ) -> Result<FileUploadRow, sqlx::Error> {
        sqlx::query_as::<_, FileUploadRow>(&format!(
            "insert into file_uploads (id, workspace_id, path, size_bytes, part_size) \
             values ($1, $2, $3, $4, $5) \
             returning id, workspace_id, path, size_bytes, part_size, parts, status, sha256, \
               completed_bytes, {TIMESTAMP}, {TIMESTAMP_UPDATED}"
        ))
        .bind(new.id)
        .bind(new.workspace_id)
        .bind(new.path)
        .bind(new.size_bytes)
        .bind(new.part_size)
        .fetch_one(pool)
        .await
    }

    pub async fn get_upload(
        pool: &PgPool,
        workspace_id: Uuid,
        upload_id: Uuid,
    ) -> Result<Option<FileUploadRow>, sqlx::Error> {
        sqlx::query_as::<_, FileUploadRow>(&format!(
            "select id, workspace_id, path, size_bytes, part_size, parts, status, sha256, \
               completed_bytes, {TIMESTAMP}, {TIMESTAMP_UPDATED} \
             from file_uploads where workspace_id = $1 and id = $2"
        ))
        .bind(workspace_id)
        .bind(upload_id)
        .fetch_optional(pool)
        .await
    }

    /// 按 part 号覆盖：`parts || {part: sha}` 是一次原子读写，重传同号幂等。
    pub async fn set_part(
        pool: &PgPool,
        workspace_id: Uuid,
        upload_id: Uuid,
        part_number: i32,
        sha256: &str,
    ) -> Result<Option<FileUploadRow>, sqlx::Error> {
        sqlx::query_as::<_, FileUploadRow>(&format!(
            "update file_uploads \
             set parts = parts || jsonb_build_object($3::text, $4::text), updated_at = now() \
             where workspace_id = $1 and id = $2 and status = 'receiving' \
             returning id, workspace_id, path, size_bytes, part_size, parts, status, sha256, \
               completed_bytes, {TIMESTAMP}, {TIMESTAMP_UPDATED}"
        ))
        .bind(workspace_id)
        .bind(upload_id)
        .bind(part_number)
        .bind(sha256)
        .fetch_optional(pool)
        .await
    }

    /// CAS：`receiving → completing`。只有一个请求能拿到行，其余拿到 `None`。
    pub async fn claim_complete(
        pool: &PgPool,
        workspace_id: Uuid,
        upload_id: Uuid,
    ) -> Result<Option<FileUploadRow>, sqlx::Error> {
        sqlx::query_as::<_, FileUploadRow>(&format!(
            "update file_uploads set status = 'completing', updated_at = now() \
             where workspace_id = $1 and id = $2 and status = 'receiving' \
             returning id, workspace_id, path, size_bytes, part_size, parts, status, sha256, \
               completed_bytes, {TIMESTAMP}, {TIMESTAMP_UPDATED}"
        ))
        .bind(workspace_id)
        .bind(upload_id)
        .fetch_optional(pool)
        .await
    }

    /// 校验失败时把 CAS 放回去，客户端补齐分片后可以重试。
    pub async fn reopen_upload(
        pool: &PgPool,
        workspace_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update file_uploads set status = 'receiving', updated_at = now() \
             where workspace_id = $1 and id = $2 and status = 'completing'",
        )
        .bind(workspace_id)
        .bind(upload_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// CAS：`completing → completed`，回填整体 sha256 与最终字节数。
    pub async fn finish_upload(
        pool: &PgPool,
        workspace_id: Uuid,
        upload_id: Uuid,
        sha256: &str,
        bytes: i64,
    ) -> Result<Option<FileUploadRow>, sqlx::Error> {
        sqlx::query_as::<_, FileUploadRow>(&format!(
            "update file_uploads \
             set status = 'completed', sha256 = $3, completed_bytes = $4, updated_at = now() \
             where workspace_id = $1 and id = $2 and status = 'completing' \
             returning id, workspace_id, path, size_bytes, part_size, parts, status, sha256, \
               completed_bytes, {TIMESTAMP}, {TIMESTAMP_UPDATED}"
        ))
        .bind(workspace_id)
        .bind(upload_id)
        .bind(sha256)
        .bind(bytes)
        .fetch_optional(pool)
        .await
    }

    pub async fn delete_upload(
        pool: &PgPool,
        workspace_id: Uuid,
        upload_id: Uuid,
    ) -> Result<Option<FileUploadRow>, sqlx::Error> {
        sqlx::query_as::<_, FileUploadRow>(&format!(
            "delete from file_uploads where workspace_id = $1 and id = $2 \
             returning id, workspace_id, path, size_bytes, part_size, parts, status, sha256, \
               completed_bytes, {TIMESTAMP}, {TIMESTAMP_UPDATED}"
        ))
        .bind(workspace_id)
        .bind(upload_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn create_grant(
        pool: &PgPool,
        token: &str,
        workspace_id: Uuid,
        path: &str,
        expires_at: &str,
    ) -> Result<FileGrantRow, sqlx::Error> {
        sqlx::query_as::<_, FileGrantRow>(
            "insert into file_grants (token, workspace_id, path, expires_at) \
             values ($1, $2, $3, $4::timestamptz) \
             returning token, workspace_id, path, \
               to_char(expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as expires_at, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at",
        )
        .bind(token)
        .bind(workspace_id)
        .bind(path)
        .bind(expires_at)
        .fetch_one(pool)
        .await
    }

    pub async fn get_grant(
        pool: &PgPool,
        token: &str,
    ) -> Result<Option<FileGrantRow>, sqlx::Error> {
        sqlx::query_as::<_, FileGrantRow>(
            "select token, workspace_id, path, \
               to_char(expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as expires_at, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at \
             from file_grants where token = $1",
        )
        .bind(token)
        .fetch_optional(pool)
        .await
    }

    pub async fn list_annotations(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<Vec<ChartAnnotationRow>, sqlx::Error> {
        sqlx::query_as::<_, ChartAnnotationRow>(&format!(
            "select id, workspace_id, chart_id, payload, {TIMESTAMP}, {TIMESTAMP_UPDATED} \
             from chart_annotations where workspace_id = $1 order by chart_id asc"
        ))
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    /// `POST` 是整条替换：唯一约束保证每个 (workspace, chart) 只有一行。
    pub async fn upsert_annotation(
        pool: &PgPool,
        id: Uuid,
        workspace_id: Uuid,
        chart_id: &str,
        payload: &serde_json::Value,
    ) -> Result<ChartAnnotationRow, sqlx::Error> {
        sqlx::query_as::<_, ChartAnnotationRow>(&format!(
            "insert into chart_annotations (id, workspace_id, chart_id, payload) \
             values ($1, $2, $3, $4) \
             on conflict (workspace_id, chart_id) do update \
               set payload = excluded.payload, updated_at = now() \
             returning id, workspace_id, chart_id, payload, {TIMESTAMP}, {TIMESTAMP_UPDATED}"
        ))
        .bind(id)
        .bind(workspace_id)
        .bind(chart_id)
        .bind(Json(payload.clone()))
        .fetch_one(pool)
        .await
    }

    pub async fn append_event(
        pool: &PgPool,
        workspace_id: Uuid,
        kind: &str,
        payload: &serde_json::Value,
    ) -> Result<WorkspaceEventRow, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceEventRow>(&format!(
            "insert into workspace_events (workspace_id, kind, payload) values ($1, $2, $3) \
             returning id, workspace_id, kind, payload, {TIMESTAMP}"
        ))
        .bind(workspace_id)
        .bind(kind)
        .bind(Json(payload.clone()))
        .fetch_one(pool)
        .await
    }

    pub async fn list_events(
        pool: &PgPool,
        workspace_id: Uuid,
        after: i64,
        limit: usize,
    ) -> Result<Vec<WorkspaceEventRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceEventRow>(&format!(
            "select id, workspace_id, kind, payload, {TIMESTAMP} \
             from workspace_events where workspace_id = $1 and id > $2 \
             order by id asc limit $3"
        ))
        .bind(workspace_id)
        .bind(after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }
}

//! 工作区文件进阶能力的仓储：分片上传、文件授权、工作区事件。
//!
//! 对应迁移 `0020_workspace_files.sql`。三条并发不变量写在 SQL 里：
//! - `claim_complete` / `finish_upload` 用 `status` 做 CAS，`complete` 只会有一个赢家；
//! - `set_part` 用 `parts || jsonb_build_object(...)` 一次原子完成"按 part 号覆盖"；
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

// ------------------------------------------------------- 备份清单（issue #20）

/// `workspace_files` 的一行：一个用户文件上次备份时的 size / mtime / 摘要。
#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceFileRow {
    pub path: String,
    pub size_bytes: i64,
    pub mtime_ns: i64,
    pub sha256: String,
    pub backed_up: bool,
}

/// 一次 upsert 的输入。`backed_up = false` 表示"事实记下了，但字节还没落 blob"。
#[derive(Debug, Clone)]
pub struct NewWorkspaceFileRow<'a> {
    pub path: &'a str,
    pub size_bytes: i64,
    pub mtime_ns: i64,
    pub sha256: &'a str,
    pub backed_up: bool,
}

/// `workspace_backup_state` 的一行。时间列是 RFC 3339（UTC，毫秒）字符串。
#[derive(Debug, Clone, Default, FromRow)]
pub struct WorkspaceBackupStateRow {
    pub last_backed_up_at: Option<String>,
    pub restore_offered_at: Option<String>,
    pub restore_incomplete: bool,
}

const STATE_TIMESTAMPS: &str = "to_char(last_backed_up_at at time zone 'UTC', \
     'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as last_backed_up_at, \
     to_char(restore_offered_at at time zone 'UTC', \
     'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as restore_offered_at";

impl WorkspaceFilesRepo {
    /// 整个清单（按 path 升序）。工作区的文件数远小于一张大表，整读即可。
    pub async fn list_files(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceFileRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceFileRow>(
            "select path, size_bytes, mtime_ns, sha256, backed_up \
             from workspace_files where workspace_id = $1 order by path asc",
        )
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    /// 批量 upsert。`(workspace_id, path)` 是主键，重复路径落成"更新"。
    ///
    /// 一次 `insert … select from unnest(...)`：整批要么都写进，要么都不写，
    /// 不会出现"扫了一半留下半个清单"。
    pub async fn upsert_files(
        pool: &PgPool,
        workspace_id: Uuid,
        files: &[NewWorkspaceFileRow<'_>],
    ) -> Result<u64, sqlx::Error> {
        if files.is_empty() {
            return Ok(0);
        }
        let paths: Vec<String> = files.iter().map(|file| file.path.to_owned()).collect();
        let sizes: Vec<i64> = files.iter().map(|file| file.size_bytes).collect();
        let mtimes: Vec<i64> = files.iter().map(|file| file.mtime_ns).collect();
        let shas: Vec<String> = files.iter().map(|file| file.sha256.to_owned()).collect();
        let backed: Vec<bool> = files.iter().map(|file| file.backed_up).collect();
        let result = sqlx::query(
            "insert into workspace_files \
               (workspace_id, path, size_bytes, mtime_ns, sha256, backed_up) \
             select $1, u.path, u.size_bytes, u.mtime_ns, u.sha256, u.backed_up \
             from unnest($2::text[], $3::bigint[], $4::bigint[], $5::text[], $6::boolean[]) \
               as u(path, size_bytes, mtime_ns, sha256, backed_up) \
             on conflict (workspace_id, path) do update \
             set size_bytes = excluded.size_bytes, \
                 mtime_ns = excluded.mtime_ns, \
                 sha256 = excluded.sha256, \
                 backed_up = excluded.backed_up, \
                 updated_at = now()",
        )
        .bind(workspace_id)
        .bind(paths)
        .bind(sizes)
        .bind(mtimes)
        .bind(shas)
        .bind(backed)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// 删掉指定路径的清单行（用户删除 / 扫描确认不存在）。
    pub async fn delete_files(
        pool: &PgPool,
        workspace_id: Uuid,
        paths: &[String],
    ) -> Result<u64, sqlx::Error> {
        if paths.is_empty() {
            return Ok(0);
        }
        let result = sqlx::query(
            "delete from workspace_files where workspace_id = $1 and path = any($2::text[])",
        )
        .bind(workspace_id)
        .bind(paths.to_vec())
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// 只保留 `keep` 里的行（一次扫描后的 prune）。
    ///
    /// 传空数组 = 清空该工作区的清单——调用方必须先确认扫描是完整的
    /// （没有读错误、恢复没中断），否则会把"恢复失败的文件"当成用户删除。
    pub async fn prune_files(
        pool: &PgPool,
        workspace_id: Uuid,
        keep: &[String],
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "delete from workspace_files \
             where workspace_id = $1 and not (path = any($2::text[]))",
        )
        .bind(workspace_id)
        .bind(keep.to_vec())
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// 备份状态；工作区还没有任何状态行时返回 `None`（调用方按默认值处理）。
    pub async fn get_backup_state(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<Option<WorkspaceBackupStateRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceBackupStateRow>(&format!(
            "select {STATE_TIMESTAMPS}, restore_incomplete \
             from workspace_backup_state where workspace_id = $1"
        ))
        .bind(workspace_id)
        .fetch_optional(pool)
        .await
    }

    /// 拿扫描租约：同工作区同时只有一个扫描。
    ///
    /// 用租约而不是会话级 advisory lock：扫描可能持续几分钟，而服务端没有
    /// "把一条连接抱在手里"的先例；租约到期（拿租约的人给的 `ttl_secs`）让
    /// 崩溃的扫描自动放行。返回 `true` = 拿到。`returning scan_token` 只有
    /// 抢到时才有行。
    pub async fn claim_backup_scan(
        pool: &PgPool,
        workspace_id: Uuid,
        token: &str,
        ttl_secs: i64,
    ) -> Result<bool, sqlx::Error> {
        let claimed = sqlx::query_scalar::<_, String>(
            "insert into workspace_backup_state \
               (workspace_id, scan_token, scan_expires_at) \
             values ($1, $2, now() + ($3::bigint * interval '1 second')) \
             on conflict (workspace_id) do update \
             set scan_token = excluded.scan_token, \
                 scan_expires_at = excluded.scan_expires_at, \
                 updated_at = now() \
             where workspace_backup_state.scan_token is null \
                or workspace_backup_state.scan_expires_at is null \
                or workspace_backup_state.scan_expires_at < now() \
             returning scan_token",
        )
        .bind(workspace_id)
        .bind(token)
        .bind(ttl_secs)
        .fetch_optional(pool)
        .await?;
        Ok(claimed.is_some())
    }

    /// 释放扫描租约（只释放自己拿到的那个 token）。
    pub async fn release_backup_scan(
        pool: &PgPool,
        workspace_id: Uuid,
        token: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update workspace_backup_state \
             set scan_token = null, scan_expires_at = null, updated_at = now() \
             where workspace_id = $1 and scan_token = $2",
        )
        .bind(workspace_id)
        .bind(token)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 置"恢复待选择"标记（已经有标记就不覆盖时间：那是同一件事）。
    pub async fn offer_restore(pool: &PgPool, workspace_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into workspace_backup_state (workspace_id, restore_offered_at) \
             values ($1, now()) \
             on conflict (workspace_id) do update \
             set restore_offered_at = coalesce(workspace_backup_state.restore_offered_at, now()), \
                 updated_at = now()",
        )
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 消费"恢复待选择"标记：返回 `true` = 这次调用真的消费到了一个标记。
    ///
    /// 两个标签页同时点，只有第一个拿到 `true`，另一个按 409 处理。
    pub async fn take_restore_offer(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let taken = sqlx::query_scalar::<_, Uuid>(
            "update workspace_backup_state set restore_offered_at = null, updated_at = now() \
             where workspace_id = $1 and restore_offered_at is not null \
             returning workspace_id",
        )
        .bind(workspace_id)
        .fetch_optional(pool)
        .await?;
        Ok(taken.is_some())
    }

    /// 记一次完整备份：`last_backed_up_at = now()`，并清掉待选择标记与
    /// "恢复不完整"标记（完整扫描已经重新对齐了清单与目录）。
    pub async fn mark_backed_up(pool: &PgPool, workspace_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into workspace_backup_state \
               (workspace_id, last_backed_up_at, restore_offered_at, restore_incomplete) \
             values ($1, now(), null, false) \
             on conflict (workspace_id) do update \
             set last_backed_up_at = now(), \
                 restore_offered_at = null, \
                 restore_incomplete = false, \
                 updated_at = now()",
        )
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 快照恢复是否完整。为真时 sync 不 prune。
    pub async fn set_restore_incomplete(
        pool: &PgPool,
        workspace_id: Uuid,
        incomplete: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into workspace_backup_state (workspace_id, restore_incomplete) \
             values ($1, $2) \
             on conflict (workspace_id) do update \
             set restore_incomplete = excluded.restore_incomplete, updated_at = now()",
        )
        .bind(workspace_id)
        .bind(incomplete)
        .execute(pool)
        .await?;
        Ok(())
    }
}

//! 工作区文件元数据的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! CAS（complete）、按 part 号覆盖、事件 id 都由 SQL 保证，
//! 这里不重复实现并发规则。

use std::collections::BTreeMap;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_db::{
    FileGrantRow, FileUploadRow, NewFileUploadRow, NewWorkspaceFileRow, WorkspaceEventRow,
    WorkspaceFileRow, WorkspaceFilesRepo,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::StoreError;
use crate::workspace_files::{
    FileGrant, FileUpload, NewWorkspaceEvent, NewWorkspaceFile, UploadStatus, WorkspaceBackupState,
    WorkspaceEvent, WorkspaceFile, WorkspaceFilesStore,
};

#[derive(Debug, Clone)]
pub struct PgWorkspaceFilesStore {
    pool: PgPool,
}

impl PgWorkspaceFilesStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn parse_parts(raw: &serde_json::Value) -> Result<BTreeMap<i32, String>, StoreError> {
    serde_json::from_value(raw.clone())
        .map_err(|err| StoreError::Unavailable(format!("parts 不是 part→sha256 映射: {err}")))
}

fn upload_from_row(row: FileUploadRow) -> Result<FileUpload, StoreError> {
    let status = UploadStatus::parse(&row.status)
        .ok_or_else(|| StoreError::Unavailable(format!("未知上传状态: {}", row.status)))?;
    Ok(FileUpload {
        id: row.id,
        workspace_id: WorkspaceId::from_uuid(row.workspace_id),
        path: row.path,
        size_bytes: u64::try_from(row.size_bytes)
            .map_err(|_| StoreError::Unavailable("上传大小不是非负数".to_owned()))?,
        part_size: u64::try_from(row.part_size)
            .map_err(|_| StoreError::Unavailable("分片大小不是非负数".to_owned()))?,
        parts: parse_parts(&row.parts.0)?,
        status,
        sha256: row.sha256,
        completed_bytes: row
            .completed_bytes
            .map(|bytes| u64::try_from(bytes).unwrap_or(0)),
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn grant_from_row(row: FileGrantRow) -> FileGrant {
    FileGrant {
        token: row.token,
        workspace_id: WorkspaceId::from_uuid(row.workspace_id),
        path: row.path,
        expires_at: row.expires_at,
        created_at: row.created_at,
    }
}

fn event_from_row(row: WorkspaceEventRow) -> WorkspaceEvent {
    WorkspaceEvent {
        id: row.id,
        workspace_id: WorkspaceId::from_uuid(row.workspace_id),
        kind: row.kind,
        payload: row.payload.0,
        created_at: row.created_at,
    }
}

fn file_from_row(row: WorkspaceFileRow) -> Result<WorkspaceFile, StoreError> {
    Ok(WorkspaceFile {
        path: row.path,
        size_bytes: u64::try_from(row.size_bytes)
            .map_err(|_| StoreError::Unavailable("清单大小不是非负数".to_owned()))?,
        mtime_ns: row.mtime_ns,
        sha256: row.sha256,
        backed_up: row.backed_up,
    })
}

fn i64_of(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Unavailable("数值超出 bigint 范围".to_owned()))
}

#[async_trait]
impl WorkspaceFilesStore for PgWorkspaceFilesStore {
    async fn create_upload(&self, upload: FileUpload) -> Result<FileUpload, StoreError> {
        let new = NewFileUploadRow {
            id: upload.id,
            workspace_id: upload.workspace_id.as_uuid(),
            path: &upload.path,
            size_bytes: i64_of(upload.size_bytes)?,
            part_size: i32::try_from(upload.part_size)
                .map_err(|_| StoreError::Unavailable("分片大小超出 integer 范围".to_owned()))?,
        };
        let row = WorkspaceFilesRepo::create_upload(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        upload_from_row(row)
    }

    async fn get_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError> {
        let row = WorkspaceFilesRepo::get_upload(&self.pool, workspace_id.as_uuid(), upload_id)
            .await
            .map_err(|err| db_error(&err))?;
        row.map(upload_from_row).transpose()
    }

    async fn set_upload_part(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
        part_number: i32,
        sha256: &str,
    ) -> Result<Option<FileUpload>, StoreError> {
        let row = WorkspaceFilesRepo::set_part(
            &self.pool,
            workspace_id.as_uuid(),
            upload_id,
            part_number,
            sha256,
        )
        .await
        .map_err(|err| db_error(&err))?;
        row.map(upload_from_row).transpose()
    }

    async fn claim_upload_complete(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError> {
        let row = WorkspaceFilesRepo::claim_complete(&self.pool, workspace_id.as_uuid(), upload_id)
            .await
            .map_err(|err| db_error(&err))?;
        row.map(upload_from_row).transpose()
    }

    async fn reopen_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<(), StoreError> {
        WorkspaceFilesRepo::reopen_upload(&self.pool, workspace_id.as_uuid(), upload_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn finish_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
        sha256: &str,
        bytes: u64,
    ) -> Result<Option<FileUpload>, StoreError> {
        let row = WorkspaceFilesRepo::finish_upload(
            &self.pool,
            workspace_id.as_uuid(),
            upload_id,
            sha256,
            i64_of(bytes)?,
        )
        .await
        .map_err(|err| db_error(&err))?;
        row.map(upload_from_row).transpose()
    }

    async fn delete_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError> {
        let row = WorkspaceFilesRepo::delete_upload(&self.pool, workspace_id.as_uuid(), upload_id)
            .await
            .map_err(|err| db_error(&err))?;
        row.map(upload_from_row).transpose()
    }

    async fn create_grant(&self, grant: FileGrant) -> Result<FileGrant, StoreError> {
        let row = WorkspaceFilesRepo::create_grant(
            &self.pool,
            &grant.token,
            grant.workspace_id.as_uuid(),
            &grant.path,
            &grant.expires_at,
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(grant_from_row(row))
    }

    async fn get_grant(&self, token: &str) -> Result<Option<FileGrant>, StoreError> {
        let row = WorkspaceFilesRepo::get_grant(&self.pool, token)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(row.map(grant_from_row))
    }

    async fn append_event(&self, event: NewWorkspaceEvent) -> Result<WorkspaceEvent, StoreError> {
        let row = WorkspaceFilesRepo::append_event(
            &self.pool,
            event.workspace_id.as_uuid(),
            &event.kind,
            &event.payload,
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(event_from_row(row))
    }

    async fn list_events(
        &self,
        workspace_id: WorkspaceId,
        after: i64,
        limit: usize,
    ) -> Result<Vec<WorkspaceEvent>, StoreError> {
        let rows =
            WorkspaceFilesRepo::list_events(&self.pool, workspace_id.as_uuid(), after, limit)
                .await
                .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(event_from_row).collect())
    }

    async fn list_files(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<WorkspaceFile>, StoreError> {
        let rows = WorkspaceFilesRepo::list_files(&self.pool, workspace_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(file_from_row).collect()
    }

    async fn upsert_files(
        &self,
        workspace_id: WorkspaceId,
        files: &[NewWorkspaceFile],
    ) -> Result<u64, StoreError> {
        let rows: Vec<NewWorkspaceFileRow<'_>> = files
            .iter()
            .map(|file| NewWorkspaceFileRow {
                path: &file.path,
                size_bytes: i64::try_from(file.size_bytes).unwrap_or(i64::MAX),
                mtime_ns: file.mtime_ns,
                sha256: &file.sha256,
                backed_up: file.backed_up,
            })
            .collect();
        WorkspaceFilesRepo::upsert_files(&self.pool, workspace_id.as_uuid(), &rows)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn delete_files(
        &self,
        workspace_id: WorkspaceId,
        paths: &[String],
    ) -> Result<u64, StoreError> {
        WorkspaceFilesRepo::delete_files(&self.pool, workspace_id.as_uuid(), paths)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn prune_files(
        &self,
        workspace_id: WorkspaceId,
        keep: &[String],
    ) -> Result<u64, StoreError> {
        WorkspaceFilesRepo::prune_files(&self.pool, workspace_id.as_uuid(), keep)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn backup_state(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceBackupState, StoreError> {
        let row = WorkspaceFilesRepo::get_backup_state(&self.pool, workspace_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        Ok(
            row.map_or_else(WorkspaceBackupState::default, |row| WorkspaceBackupState {
                last_backed_up_at: row.last_backed_up_at,
                restore_offered_at: row.restore_offered_at,
                restore_incomplete: row.restore_incomplete,
            }),
        )
    }

    async fn claim_backup_scan(
        &self,
        workspace_id: WorkspaceId,
        token: &str,
        ttl_secs: u64,
    ) -> Result<bool, StoreError> {
        WorkspaceFilesRepo::claim_backup_scan(
            &self.pool,
            workspace_id.as_uuid(),
            token,
            i64::try_from(ttl_secs).unwrap_or(i64::MAX),
        )
        .await
        .map_err(|err| db_error(&err))
    }

    async fn release_backup_scan(
        &self,
        workspace_id: WorkspaceId,
        token: &str,
    ) -> Result<(), StoreError> {
        WorkspaceFilesRepo::release_backup_scan(&self.pool, workspace_id.as_uuid(), token)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn offer_restore(&self, workspace_id: WorkspaceId) -> Result<(), StoreError> {
        WorkspaceFilesRepo::offer_restore(&self.pool, workspace_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn take_restore_offer(&self, workspace_id: WorkspaceId) -> Result<bool, StoreError> {
        WorkspaceFilesRepo::take_restore_offer(&self.pool, workspace_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn mark_backed_up(&self, workspace_id: WorkspaceId) -> Result<(), StoreError> {
        WorkspaceFilesRepo::mark_backed_up(&self.pool, workspace_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn set_restore_incomplete(
        &self,
        workspace_id: WorkspaceId,
        incomplete: bool,
    ) -> Result<(), StoreError> {
        WorkspaceFilesRepo::set_restore_incomplete(&self.pool, workspace_id.as_uuid(), incomplete)
            .await
            .map_err(|err| db_error(&err))
    }
}

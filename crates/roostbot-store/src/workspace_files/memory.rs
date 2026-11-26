//! 工作区文件元数据的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现一致：complete 是 CAS；分片按号覆盖；批注按
//! `(workspace_id, chart_id)` 唯一；事件 id 单调递增。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use uuid::Uuid;

use crate::StoreError;
use crate::workspace_files::{
    ChartAnnotation, FileGrant, FileUpload, NewWorkspaceEvent, UploadStatus, WorkspaceEvent,
    WorkspaceFilesStore,
};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Default)]
struct Inner {
    uploads: HashMap<Uuid, FileUpload>,
    grants: HashMap<String, FileGrant>,
    annotations: HashMap<(WorkspaceId, String), ChartAnnotation>,
    events: Vec<WorkspaceEvent>,
    next_event_id: i64,
}

#[derive(Debug, Default)]
pub struct MemoryWorkspaceFilesStore {
    inner: Mutex<Inner>,
}

impl MemoryWorkspaceFilesStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl WorkspaceFilesStore for MemoryWorkspaceFilesStore {
    async fn create_upload(&self, upload: FileUpload) -> Result<FileUpload, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        if inner.uploads.contains_key(&upload.id) {
            return Err(StoreError::Conflict(format!("上传已存在: {}", upload.id)));
        }
        let timestamp = now();
        let stored = FileUpload {
            status: UploadStatus::Receiving,
            sha256: None,
            completed_bytes: None,
            created_at: timestamp.clone(),
            updated_at: timestamp,
            ..upload
        };
        inner.uploads.insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn get_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("工作区文件存储锁未被毒化")
            .uploads
            .get(&upload_id)
            .filter(|upload| upload.workspace_id == workspace_id)
            .cloned())
    }

    async fn set_upload_part(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
        part_number: i32,
        sha256: &str,
    ) -> Result<Option<FileUpload>, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let Some(upload) = inner
            .uploads
            .get_mut(&upload_id)
            .filter(|upload| upload.workspace_id == workspace_id)
        else {
            return Ok(None);
        };
        if upload.status != UploadStatus::Receiving {
            return Ok(None);
        }
        upload.parts.insert(part_number, sha256.to_owned());
        upload.updated_at = now();
        Ok(Some(upload.clone()))
    }

    async fn claim_upload_complete(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let Some(upload) = inner
            .uploads
            .get_mut(&upload_id)
            .filter(|upload| upload.workspace_id == workspace_id)
        else {
            return Ok(None);
        };
        if upload.status != UploadStatus::Receiving {
            return Ok(None);
        }
        upload.status = UploadStatus::Completing;
        upload.updated_at = now();
        Ok(Some(upload.clone()))
    }

    async fn reopen_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        if let Some(upload) = inner
            .uploads
            .get_mut(&upload_id)
            .filter(|upload| upload.workspace_id == workspace_id)
            && upload.status == UploadStatus::Completing
        {
            upload.status = UploadStatus::Receiving;
            upload.updated_at = now();
        }
        Ok(())
    }

    async fn finish_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
        sha256: &str,
        bytes: u64,
    ) -> Result<Option<FileUpload>, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let Some(upload) = inner
            .uploads
            .get_mut(&upload_id)
            .filter(|upload| upload.workspace_id == workspace_id)
        else {
            return Ok(None);
        };
        if upload.status != UploadStatus::Completing {
            return Ok(None);
        }
        upload.status = UploadStatus::Completed;
        upload.sha256 = Some(sha256.to_owned());
        upload.completed_bytes = Some(bytes);
        upload.updated_at = now();
        Ok(Some(upload.clone()))
    }

    async fn delete_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let owned = inner
            .uploads
            .get(&upload_id)
            .is_some_and(|upload| upload.workspace_id == workspace_id);
        Ok(if owned {
            inner.uploads.remove(&upload_id)
        } else {
            None
        })
    }

    async fn create_grant(&self, grant: FileGrant) -> Result<FileGrant, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        if inner.grants.contains_key(&grant.token) {
            return Err(StoreError::Conflict(format!(
                "授权令牌已存在: {}",
                grant.token
            )));
        }
        let timestamp = now();
        let stored = FileGrant {
            created_at: timestamp,
            ..grant
        };
        inner.grants.insert(stored.token.clone(), stored.clone());
        Ok(stored)
    }

    async fn get_grant(&self, token: &str) -> Result<Option<FileGrant>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("工作区文件存储锁未被毒化")
            .grants
            .get(token)
            .cloned())
    }

    async fn list_annotations(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<ChartAnnotation>, StoreError> {
        let inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let mut found: Vec<ChartAnnotation> = inner
            .annotations
            .values()
            .filter(|annotation| annotation.workspace_id == workspace_id)
            .cloned()
            .collect();
        found.sort_by(|left, right| left.chart_id.cmp(&right.chart_id));
        Ok(found)
    }

    async fn upsert_annotation(
        &self,
        id: Uuid,
        workspace_id: WorkspaceId,
        chart_id: &str,
        payload: serde_json::Value,
    ) -> Result<ChartAnnotation, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let key = (workspace_id, chart_id.to_owned());
        let timestamp = now();
        if let Some(existing) = inner.annotations.get_mut(&key) {
            existing.payload = payload;
            existing.updated_at = timestamp;
            return Ok(existing.clone());
        }
        let stored = ChartAnnotation {
            id,
            workspace_id,
            chart_id: chart_id.to_owned(),
            payload,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        inner.annotations.insert(key, stored.clone());
        Ok(stored)
    }

    async fn append_event(&self, event: NewWorkspaceEvent) -> Result<WorkspaceEvent, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        inner.next_event_id += 1;
        let stored = WorkspaceEvent {
            id: inner.next_event_id,
            workspace_id: event.workspace_id,
            kind: event.kind,
            payload: event.payload,
            created_at: now(),
        };
        inner.events.push(stored.clone());
        Ok(stored)
    }

    async fn list_events(
        &self,
        workspace_id: WorkspaceId,
        after: i64,
        limit: usize,
    ) -> Result<Vec<WorkspaceEvent>, StoreError> {
        let inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let mut found: Vec<WorkspaceEvent> = inner
            .events
            .iter()
            .filter(|event| event.workspace_id == workspace_id && event.id > after)
            .cloned()
            .collect();
        found.sort_by_key(|event| event.id);
        found.truncate(limit);
        Ok(found)
    }
}

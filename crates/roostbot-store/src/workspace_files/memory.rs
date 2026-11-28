//! 工作区文件元数据的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现一致：complete 是 CAS；分片按号覆盖；事件 id 单调递增。

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use uuid::Uuid;

use crate::StoreError;
use crate::workspace_files::{
    FileGrant, FileUpload, NewWorkspaceEvent, NewWorkspaceFile, UploadStatus, WorkspaceBackupState,
    WorkspaceEvent, WorkspaceFile, WorkspaceFilesStore,
};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 备份清单 + 状态 + 扫描租约。租约在内存里用 [`Instant`] 判过期，
/// 与 Postgres 实现的 TTL 语义一致（不落库是因为内存实现本来就没有第二个进程）。
#[derive(Debug, Default)]
struct BackupInner {
    files: HashMap<WorkspaceId, BTreeMap<String, WorkspaceFile>>,
    states: HashMap<WorkspaceId, WorkspaceBackupState>,
    scans: HashMap<WorkspaceId, (String, Instant)>,
}

#[derive(Debug, Default)]
struct Inner {
    uploads: HashMap<Uuid, FileUpload>,
    grants: HashMap<String, FileGrant>,
    events: Vec<WorkspaceEvent>,
    next_event_id: i64,
    backup: BackupInner,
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

    async fn list_files(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<WorkspaceFile>, StoreError> {
        let inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        Ok(inner
            .backup
            .files
            .get(&workspace_id)
            .map(|rows| rows.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn upsert_files(
        &self,
        workspace_id: WorkspaceId,
        files: &[NewWorkspaceFile],
    ) -> Result<u64, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let rows = inner.backup.files.entry(workspace_id).or_default();
        let mut written = 0;
        for file in files {
            rows.insert(
                file.path.clone(),
                WorkspaceFile {
                    path: file.path.clone(),
                    size_bytes: file.size_bytes,
                    mtime_ns: file.mtime_ns,
                    sha256: file.sha256.clone(),
                    backed_up: file.backed_up,
                },
            );
            written += 1;
        }
        Ok(written)
    }

    async fn delete_files(
        &self,
        workspace_id: WorkspaceId,
        paths: &[String],
    ) -> Result<u64, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let Some(rows) = inner.backup.files.get_mut(&workspace_id) else {
            return Ok(0);
        };
        let mut deleted = 0;
        for path in paths {
            if rows.remove(path).is_some() {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    async fn prune_files(
        &self,
        workspace_id: WorkspaceId,
        keep: &[String],
    ) -> Result<u64, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let Some(rows) = inner.backup.files.get_mut(&workspace_id) else {
            return Ok(0);
        };
        let before = rows.len();
        let keep: std::collections::HashSet<&str> = keep.iter().map(String::as_str).collect();
        rows.retain(|path, _| keep.contains(path.as_str()));
        Ok(u64::try_from(before - rows.len()).unwrap_or(u64::MAX))
    }

    async fn backup_state(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceBackupState, StoreError> {
        let inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        Ok(inner
            .backup
            .states
            .get(&workspace_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn claim_backup_scan(
        &self,
        workspace_id: WorkspaceId,
        token: &str,
        ttl_secs: u64,
    ) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let now = Instant::now();
        let held = inner
            .backup
            .scans
            .get(&workspace_id)
            .is_some_and(|(_, expires_at)| now < *expires_at);
        if held {
            return Ok(false);
        }
        // 到期时间由**这次** claim 的 TTL 决定（与 Postgres 实现的
        // `now() + ttl` 一致）：后来者用更长的 TTL 也不能续租别人的锁。
        inner.backup.scans.insert(
            workspace_id,
            (token.to_owned(), now + Duration::from_secs(ttl_secs)),
        );
        Ok(true)
    }

    async fn release_backup_scan(
        &self,
        workspace_id: WorkspaceId,
        token: &str,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let owned = inner
            .backup
            .scans
            .get(&workspace_id)
            .is_some_and(|(held, _)| held == token);
        if owned {
            inner.backup.scans.remove(&workspace_id);
        }
        Ok(())
    }

    async fn offer_restore(&self, workspace_id: WorkspaceId) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let state = inner.backup.states.entry(workspace_id).or_default();
        if state.restore_offered_at.is_none() {
            state.restore_offered_at = Some(now());
        }
        Ok(())
    }

    async fn take_restore_offer(&self, workspace_id: WorkspaceId) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let Some(state) = inner.backup.states.get_mut(&workspace_id) else {
            return Ok(false);
        };
        Ok(state.restore_offered_at.take().is_some())
    }

    async fn mark_backed_up(&self, workspace_id: WorkspaceId) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        let state = inner.backup.states.entry(workspace_id).or_default();
        state.last_backed_up_at = Some(now());
        state.restore_offered_at = None;
        state.restore_incomplete = false;
        Ok(())
    }

    async fn set_restore_incomplete(
        &self,
        workspace_id: WorkspaceId,
        incomplete: bool,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("工作区文件存储锁未被毒化");
        inner
            .backup
            .states
            .entry(workspace_id)
            .or_default()
            .restore_incomplete = incomplete;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64, sha: &str) -> NewWorkspaceFile {
        NewWorkspaceFile {
            path: path.to_owned(),
            size_bytes: size,
            mtime_ns: 1_700_000_000_000_000_000,
            sha256: sha.to_owned(),
            backed_up: true,
        }
    }

    #[tokio::test]
    async fn manifest_upsert_updates_and_prunes() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        store
            .upsert_files(
                workspace_id,
                &[file("docs/b.md", 2, &sha_b), file("a.txt", 1, &sha_a)],
            )
            .await
            .unwrap();

        let listed = store.list_files(workspace_id).await.unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|row| row.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a.txt", "docs/b.md"],
            "清单按 path 升序"
        );
        assert!(listed.iter().all(|row| row.backed_up));

        // 同名路径是更新，不是第二行。
        let updated = "c".repeat(64);
        store
            .upsert_files(workspace_id, &[file("a.txt", 9, &updated)])
            .await
            .unwrap();
        let listed = store.list_files(workspace_id).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].size_bytes, 9);
        assert_eq!(listed[0].sha256, updated);

        assert_eq!(
            store
                .prune_files(workspace_id, &["a.txt".to_owned()])
                .await
                .unwrap(),
            1
        );
        let listed = store.list_files(workspace_id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "a.txt");
    }

    #[tokio::test]
    async fn delete_files_ignores_unknown_paths() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        store
            .upsert_files(
                workspace_id,
                &[file("a", 1, &"1".repeat(64)), file("b", 1, &"2".repeat(64))],
            )
            .await
            .unwrap();
        let deleted = store
            .delete_files(workspace_id, &["a".to_owned(), "missing".to_owned()])
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(store.list_files(workspace_id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn scan_lease_is_exclusive_and_releases_by_token() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        assert!(
            store
                .claim_backup_scan(workspace_id, "one", 600)
                .await
                .unwrap()
        );
        assert!(
            !store
                .claim_backup_scan(workspace_id, "two", 600)
                .await
                .unwrap(),
            "同工作区第二个扫描必须被拒"
        );
        // 拿别人的 token 释放不动。
        store
            .release_backup_scan(workspace_id, "two")
            .await
            .unwrap();
        assert!(
            !store
                .claim_backup_scan(workspace_id, "two", 600)
                .await
                .unwrap()
        );
        store
            .release_backup_scan(workspace_id, "one")
            .await
            .unwrap();
        assert!(
            store
                .claim_backup_scan(workspace_id, "two", 600)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn scan_lease_expires_after_ttl() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        assert!(
            store
                .claim_backup_scan(workspace_id, "crashed", 0)
                .await
                .unwrap()
        );
        // ttl = 0：下一次尝试立刻视为过期。
        assert!(
            store
                .claim_backup_scan(workspace_id, "retry", 600)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn restore_offer_is_set_once_and_taken_once() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        assert!(
            store
                .backup_state(workspace_id)
                .await
                .unwrap()
                .restore_offered_at
                .is_none()
        );

        store.offer_restore(workspace_id).await.unwrap();
        let first = store
            .backup_state(workspace_id)
            .await
            .unwrap()
            .restore_offered_at;
        assert!(first.is_some());
        store.offer_restore(workspace_id).await.unwrap();
        assert_eq!(
            store
                .backup_state(workspace_id)
                .await
                .unwrap()
                .restore_offered_at,
            first,
            "重复 offer 不覆盖时间"
        );

        assert!(store.take_restore_offer(workspace_id).await.unwrap());
        assert!(!store.take_restore_offer(workspace_id).await.unwrap());
    }

    #[tokio::test]
    async fn mark_backed_up_clears_offer_and_incomplete() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        store.offer_restore(workspace_id).await.unwrap();
        store
            .set_restore_incomplete(workspace_id, true)
            .await
            .unwrap();
        store.mark_backed_up(workspace_id).await.unwrap();

        let state = store.backup_state(workspace_id).await.unwrap();
        assert!(state.last_backed_up_at.is_some());
        assert!(state.restore_offered_at.is_none());
        assert!(!state.restore_incomplete);
    }
}

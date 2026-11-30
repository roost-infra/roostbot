//! 内存实现：无数据库的契约测试与本地演示。

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::{
    NewWorkflowRun, WorkflowRecord, WorkflowRun, WorkflowRunStatus, WorkflowRunStep,
    WorkflowSource, WorkflowStore, WorkflowStoreError,
};

#[derive(Debug, Default)]
struct Inner {
    workflows: BTreeMap<(String, String), WorkflowRecord>,
    runs: BTreeMap<Uuid, WorkflowRun>,
    steps: BTreeMap<(Uuid, String, i32), WorkflowRunStep>,
}

/// 内存 workflow 存储。
#[derive(Debug, Default)]
pub struct MemoryWorkflowStore {
    inner: Mutex<Inner>,
}

impl MemoryWorkflowStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[async_trait]
impl WorkflowStore for MemoryWorkflowStore {
    async fn create(&self, record: WorkflowRecord) -> Result<WorkflowRecord, WorkflowStoreError> {
        let key = (record.owner_id.clone(), record.name.clone());
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        if inner.workflows.contains_key(&key) {
            return Err(WorkflowStoreError::Conflict(record.name));
        }
        let timestamp = now();
        let mut record = record;
        record.source = WorkflowSource::User;
        record.version = 1;
        record.enabled = true;
        record.created_at.clone_from(&timestamp);
        record.updated_at = timestamp;
        inner.workflows.insert(key, record.clone());
        Ok(record)
    }

    async fn update(
        &self,
        record: WorkflowRecord,
        expected_version: Option<i64>,
    ) -> Result<WorkflowRecord, WorkflowStoreError> {
        let key = (record.owner_id.clone(), record.name.clone());
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let Some(existing) = inner.workflows.get(&key) else {
            return Err(WorkflowStoreError::NotFound(record.name));
        };
        if expected_version.is_some_and(|expected| expected != existing.version) {
            return Err(WorkflowStoreError::VersionConflict);
        }
        let mut updated = record;
        updated.id = existing.id;
        updated.source = WorkflowSource::User;
        updated.version = existing.version.saturating_add(1);
        updated.enabled = existing.enabled;
        updated.created_at.clone_from(&existing.created_at);
        updated.updated_at = now();
        inner.workflows.insert(key, updated.clone());
        Ok(updated)
    }

    async fn get(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<WorkflowRecord>, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        Ok(inner
            .workflows
            .get(&(owner_id.to_owned(), name.to_owned()))
            .cloned())
    }

    async fn get_by_id(&self, id: Uuid) -> Result<Option<WorkflowRecord>, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        Ok(inner
            .workflows
            .values()
            .find(|record| record.id == id)
            .cloned())
    }

    async fn list(
        &self,
        owner_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkflowRecord>, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let mut records: Vec<WorkflowRecord> = inner
            .workflows
            .values()
            .filter(|record| record.owner_id == owner_id)
            .cloned()
            .collect();
        records.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.name.cmp(&right.name))
        });
        records.truncate(limit);
        Ok(records)
    }

    async fn delete(&self, owner_id: &str, name: &str) -> Result<bool, WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        Ok(inner
            .workflows
            .remove(&(owner_id.to_owned(), name.to_owned()))
            .is_some())
    }

    async fn create_run(&self, new: NewWorkflowRun) -> Result<WorkflowRun, WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let run = WorkflowRun {
            id: new.id,
            workflow_id: new.workflow_id,
            name: new.name,
            owner_id: new.owner_id,
            org_id: new.org_id,
            thread_id: new.thread_id,
            parent_run_id: new.parent_run_id,
            status: WorkflowRunStatus::Queued,
            params: new.params,
            result_ref: None,
            error: None,
            tokens: None,
            current_step: None,
            started_at: None,
            ended_at: None,
            created_at: now(),
        };
        inner.runs.insert(run.id, run.clone());
        Ok(run)
    }

    async fn get_run(&self, run_id: Uuid) -> Result<Option<WorkflowRun>, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        Ok(inner.runs.get(&run_id).cloned())
    }

    async fn list_runs(
        &self,
        owner_id: &str,
        workflow_name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkflowRun>, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let mut runs: Vec<WorkflowRun> = inner
            .runs
            .values()
            .filter(|run| run.owner_id == owner_id)
            .filter(|run| workflow_name.is_none_or(|name| run.name == name))
            .cloned()
            .collect();
        runs.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        runs.truncate(limit);
        Ok(runs)
    }

    async fn claim_run(&self, run_id: Uuid) -> Result<bool, WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let Some(run) = inner.runs.get_mut(&run_id) else {
            return Ok(false);
        };
        if run.status != WorkflowRunStatus::Queued {
            return Ok(false);
        }
        run.status = WorkflowRunStatus::Running;
        run.started_at = Some(now());
        Ok(true)
    }

    async fn set_current_step(
        &self,
        run_id: Uuid,
        step: Option<&str>,
    ) -> Result<(), WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        if let Some(run) = inner.runs.get_mut(&run_id) {
            run.current_step = step.map(str::to_owned);
        }
        Ok(())
    }

    async fn finish_run(
        &self,
        run_id: Uuid,
        status: WorkflowRunStatus,
        result_ref: Option<&str>,
        error: Option<&str>,
        tokens: Option<&Value>,
    ) -> Result<bool, WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let Some(run) = inner.runs.get_mut(&run_id) else {
            return Ok(false);
        };
        if run.status.is_terminal() {
            return Ok(false);
        }
        run.status = status;
        run.result_ref = result_ref.map(str::to_owned);
        run.error = error.map(str::to_owned);
        run.tokens = tokens.cloned();
        run.current_step = None;
        run.ended_at = Some(now());
        Ok(true)
    }

    async fn cancel_run(&self, run_id: Uuid, owner_id: &str) -> Result<bool, WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let Some(run) = inner.runs.get_mut(&run_id) else {
            return Ok(false);
        };
        if run.owner_id != owner_id || run.status.is_terminal() {
            return Ok(false);
        }
        run.status = WorkflowRunStatus::Cancelled;
        run.ended_at = Some(now());
        run.current_step = None;
        Ok(true)
    }

    async fn is_cancelled(&self, run_id: Uuid) -> Result<bool, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        Ok(inner
            .runs
            .get(&run_id)
            .is_some_and(|run| run.status == WorkflowRunStatus::Cancelled))
    }

    async fn upsert_step(&self, step: WorkflowRunStep) -> Result<(), WorkflowStoreError> {
        let mut inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        inner
            .steps
            .insert((step.run_id, step.step_id.clone(), step.attempt), step);
        Ok(())
    }

    async fn list_steps(&self, run_id: Uuid) -> Result<Vec<WorkflowRunStep>, WorkflowStoreError> {
        let inner = self.inner.lock().expect("workflow 存储锁未被毒化");
        let mut steps: Vec<WorkflowRunStep> = inner
            .steps
            .values()
            .filter(|step| step.run_id == run_id)
            .cloned()
            .collect();
        steps.sort_by(|left, right| {
            left.started_at
                .cmp(&right.started_at)
                .then_with(|| left.step_id.cmp(&right.step_id))
        });
        Ok(steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(name: &str) -> WorkflowRecord {
        WorkflowRecord {
            id: Uuid::now_v7(),
            owner_id: "u1".to_owned(),
            org_id: None,
            name: name.to_owned(),
            description: None,
            source: WorkflowSource::User,
            definition: json!({"steps": [{"id": "a", "type": "pass"}]}),
            definition_hash: "h".to_owned(),
            version: 0,
            enabled: true,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[tokio::test]
    async fn create_conflict_and_version_cas() {
        let store = MemoryWorkflowStore::new();
        let created = store.create(record("a")).await.expect("创建");
        assert_eq!(created.version, 1);
        assert!(matches!(
            store.create(record("a")).await,
            Err(WorkflowStoreError::Conflict(_))
        ));

        let updated = store.update(record("a"), Some(1)).await.expect("更新");
        assert_eq!(updated.version, 2);
        assert!(matches!(
            store.update(record("a"), Some(1)).await,
            Err(WorkflowStoreError::VersionConflict)
        ));
    }

    #[tokio::test]
    async fn run_lifecycle_is_cas() {
        let store = MemoryWorkflowStore::new();
        let run_id = Uuid::now_v7();
        store
            .create_run(NewWorkflowRun {
                id: run_id,
                workflow_id: None,
                name: "a".to_owned(),
                owner_id: "u1".to_owned(),
                org_id: None,
                thread_id: Uuid::now_v7(),
                parent_run_id: None,
                params: json!({}),
            })
            .await
            .expect("建 run");
        assert!(store.claim_run(run_id).await.unwrap());
        assert!(!store.claim_run(run_id).await.unwrap());
        assert!(store.cancel_run(run_id, "u1").await.unwrap());
        assert!(store.is_cancelled(run_id).await.unwrap());
        assert!(
            !store
                .finish_run(run_id, WorkflowRunStatus::Completed, None, None, None)
                .await
                .unwrap()
        );
        assert!(!store.cancel_run(run_id, "u2").await.unwrap());
    }
}

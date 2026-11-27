//! 子代理登记表的内存实现：契约测试与无数据库模式用。
//!
//! 槽位语义与 Postgres 的部分唯一索引一一对应：同一父线程、同一槽位、
//! `status = running` 只能有一行。内存实现用一把 `Mutex` 把
//! "挑槽 + 插入"做成原子操作，所以不需要重试。

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::{RunId, ThreadId, TurnId};

use super::{
    MAX_NAME_LEN, NewSubAgent, SubAgentRecord, SubAgentStatus, SubAgentStore, SubAgentStoreError,
};
use crate::StoreError;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Debug, Default)]
pub struct MemorySubAgentStore {
    records: Mutex<Vec<SubAgentRecord>>,
}

impl MemorySubAgentStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// 找一个空闲槽位（`1..=max`）。全部被占 → `None`。
fn free_slot(records: &[SubAgentRecord], parent: ThreadId, max: u32) -> Option<u32> {
    (1..=max).find(|slot| {
        !records.iter().any(|record| {
            record.parent_thread_id == parent
                && record.status == SubAgentStatus::Running
                && record.slot == *slot
        })
    })
}

#[async_trait]
impl SubAgentStore for MemorySubAgentStore {
    async fn register(
        &self,
        new: NewSubAgent<'_>,
        max_concurrency: u32,
    ) -> Result<SubAgentRecord, SubAgentStoreError> {
        let name = new.name.trim();
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err(SubAgentStoreError::Duplicate(new.name.to_owned()));
        }
        let mut records = self.records.lock().expect("子代理表的锁未被毒化");
        if records
            .iter()
            .any(|record| record.name == name || record.thread_id == new.thread_id)
        {
            return Err(SubAgentStoreError::Duplicate(name.to_owned()));
        }
        let Some(slot) = free_slot(&records, new.parent_thread_id, max_concurrency) else {
            return Err(SubAgentStoreError::Full {
                limit: max_concurrency,
            });
        };
        let stamp = now();
        let record = SubAgentRecord {
            name: name.to_owned(),
            thread_id: new.thread_id,
            parent_thread_id: new.parent_thread_id,
            user_id: new.user_id.to_owned(),
            parent_turn_id: new.parent_turn_id,
            depth: new.depth,
            slot,
            status: SubAgentStatus::Running,
            role: new.role.map(str::to_owned),
            run_id: new.run_id,
            turn_id: new.turn_id,
            summary: None,
            created_at: stamp.clone(),
            updated_at: stamp,
        };
        records.push(record.clone());
        Ok(record)
    }

    async fn get(&self, name: &str) -> Result<Option<SubAgentRecord>, StoreError> {
        Ok(self
            .records
            .lock()
            .expect("子代理表的锁未被毒化")
            .iter()
            .find(|record| record.name == name)
            .cloned())
    }

    async fn by_thread(&self, thread_id: ThreadId) -> Result<Option<SubAgentRecord>, StoreError> {
        Ok(self
            .records
            .lock()
            .expect("子代理表的锁未被毒化")
            .iter()
            .find(|record| record.thread_id == thread_id)
            .cloned())
    }

    async fn list_by_parent(
        &self,
        parent_thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<SubAgentRecord>, StoreError> {
        let records = self.records.lock().expect("子代理表的锁未被毒化");
        let mut rows: Vec<SubAgentRecord> = records
            .iter()
            .filter(|record| record.parent_thread_id == parent_thread_id)
            .filter(|record| record.user_id == user_id)
            .cloned()
            .collect();
        rows.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(rows)
    }

    async fn reopen(
        &self,
        name: &str,
        run_id: RunId,
        turn_id: TurnId,
        max_concurrency: u32,
    ) -> Result<SubAgentRecord, SubAgentStoreError> {
        let mut records = self.records.lock().expect("子代理表的锁未被毒化");
        let index = records
            .iter()
            .position(|record| record.name == name)
            .ok_or_else(|| SubAgentStoreError::NotFound(name.to_owned()))?;
        if records[index].status == SubAgentStatus::Running {
            return Err(SubAgentStoreError::Running(name.to_owned()));
        }
        let parent = records[index].parent_thread_id;
        let Some(slot) = free_slot(&records, parent, max_concurrency) else {
            return Err(SubAgentStoreError::Full {
                limit: max_concurrency,
            });
        };
        let record = &mut records[index];
        record.slot = slot;
        record.status = SubAgentStatus::Running;
        record.run_id = run_id;
        record.turn_id = turn_id;
        record.summary = None;
        record.updated_at = now();
        Ok(record.clone())
    }

    async fn finish(
        &self,
        name: &str,
        status: SubAgentStatus,
        summary: Option<&str>,
    ) -> Result<(), StoreError> {
        let mut records = self.records.lock().expect("子代理表的锁未被毒化");
        let Some(record) = records.iter_mut().find(|record| record.name == name) else {
            // 行已被 `DELETE /subagents/{name}` 移除：不算错误。
            return Ok(());
        };
        if record.status.is_terminal() {
            return Ok(());
        }
        record.status = status;
        if let Some(summary) = summary {
            record.summary = Some(summary.to_owned());
        }
        record.updated_at = now();
        Ok(())
    }

    async fn remove(&self, name: &str) -> Result<bool, StoreError> {
        let mut records = self.records.lock().expect("子代理表的锁未被毒化");
        let before = records.len();
        records.retain(|record| record.name != name);
        Ok(records.len() != before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(name: &str, thread_id: ThreadId, parent: ThreadId) -> NewSubAgent<'_> {
        NewSubAgent {
            name,
            thread_id,
            parent_thread_id: parent,
            user_id: "user-a",
            parent_turn_id: TurnId::now(),
            depth: 1,
            role: Some("research"),
            run_id: RunId::now(),
            turn_id: TurnId::now(),
        }
    }

    #[tokio::test]
    async fn slots_cap_at_the_configured_limit() {
        let store = MemorySubAgentStore::new();
        let parent = ThreadId::now();
        for index in 0..3 {
            store
                .register(new(&format!("sa-{index}"), ThreadId::now(), parent), 3)
                .await
                .expect("前三个应成功");
        }
        let err = store
            .register(new("sa-4", ThreadId::now(), parent), 3)
            .await
            .unwrap_err();
        assert!(matches!(err, SubAgentStoreError::Full { limit: 3 }));

        // 结束一个 → 槽位释放。
        store
            .finish("sa-0", SubAgentStatus::Completed, Some("done"))
            .await
            .unwrap();
        store
            .register(new("sa-5", ThreadId::now(), parent), 3)
            .await
            .expect("释放后应能再登记");
    }

    #[tokio::test]
    async fn reopen_requires_terminal_and_frees_the_old_slot() {
        let store = MemorySubAgentStore::new();
        let parent = ThreadId::now();
        let record = store
            .register(new("sa-a", ThreadId::now(), parent), 3)
            .await
            .unwrap();
        let running = store
            .reopen("sa-a", RunId::now(), TurnId::now(), 3)
            .await
            .unwrap_err();
        assert!(matches!(running, SubAgentStoreError::Running(_)));

        store
            .finish("sa-a", SubAgentStatus::Completed, None)
            .await
            .unwrap();
        let reopened = store
            .reopen("sa-a", RunId::now(), TurnId::now(), 3)
            .await
            .unwrap();
        assert_eq!(reopened.slot, record.slot);
        assert_eq!(reopened.status, SubAgentStatus::Running);
        assert!(reopened.summary.is_none());
    }

    #[tokio::test]
    async fn list_is_filtered_by_owner_and_parent() {
        let store = MemorySubAgentStore::new();
        let parent = ThreadId::now();
        let mut other = new("sa-other", ThreadId::now(), parent);
        other.user_id = "user-b";
        store.register(other, 3).await.unwrap();
        store
            .register(new("sa-mine", ThreadId::now(), parent), 3)
            .await
            .unwrap();

        let mine = store.list_by_parent(parent, "user-a").await.unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].name, "sa-mine");
    }
}

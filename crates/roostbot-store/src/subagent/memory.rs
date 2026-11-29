//! 子代理登记表的内存实现：契约测试与无数据库模式用。
//!
//! 槽位语义与 Postgres 的部分唯一索引一一对应：同一父线程、同一槽位、
//! `status = running` 只能有一行。内存实现用一把 `Mutex` 把
//! "挑槽 + 插入"做成原子操作，所以不需要重试。

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::{CheckpointWrite, RunId, SubAgentCheckpoint, ThreadId, TurnId};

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
    /// 断点：与 PG 的 `subagent_checkpoints` 同键（一名一行）。
    checkpoints: Mutex<Vec<SubAgentCheckpoint>>,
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
        let snapshot = record.clone();
        drop(records);
        // 与 PG 的 `reopen` 同语义：新回合开始时清掉上一回合的结案报告（断点里的
        // `report` 列），否则"这一回合没汇报"会继续读到上一回合的结论。
        // 故意**不**清 goal / constraints：那是任务契约，跨回合有效。
        if let Some(checkpoint) = self
            .checkpoints
            .lock()
            .expect("断点表的锁未被毒化")
            .iter_mut()
            .find(|item| item.name == name)
        {
            checkpoint.report = None;
            checkpoint.artifacts = Vec::new();
            checkpoint.updated_at = now();
        }
        Ok(snapshot)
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
        let removed = records.len() != before;
        drop(records);
        // 断点跟着登记行走（PG 侧是 `on delete cascade`）。
        self.checkpoints
            .lock()
            .expect("断点表的锁未被毒化")
            .retain(|checkpoint| checkpoint.name != name);
        Ok(removed)
    }

    async fn checkpoint(&self, name: &str) -> Result<Option<SubAgentCheckpoint>, StoreError> {
        Ok(self
            .checkpoints
            .lock()
            .expect("断点表的锁未被毒化")
            .iter()
            .find(|checkpoint| checkpoint.name == name)
            .cloned())
    }

    async fn save_checkpoint(
        &self,
        name: &str,
        write: CheckpointWrite<'_>,
    ) -> Result<SubAgentCheckpoint, StoreError> {
        // 只有登记过的子代理才能有断点（PG 侧是外键 `references subagents (name)`）。
        // 收尾 watcher 可能在 `DELETE /subagents/{name}` 之后才跑到这里，不能凭空
        // 造出一行孤儿断点。
        if !self
            .records
            .lock()
            .expect("子代理表的锁未被毒化")
            .iter()
            .any(|record| record.name == name)
        {
            return Err(StoreError::Unavailable(format!(
                "子代理不存在，断点不写入: {name}"
            )));
        }
        let mut checkpoints = self.checkpoints.lock().expect("断点表的锁未被毒化");
        let index = if let Some(index) = checkpoints.iter().position(|item| item.name == name) {
            index
        } else {
            checkpoints.push(SubAgentCheckpoint::empty(name));
            checkpoints.len() - 1
        };
        let checkpoint = &mut checkpoints[index];
        // 列级 patch：与 PG 的 `coalesce($n, 列)` 逐字段一致。
        if let Some(turn_id) = write.turn_id {
            checkpoint.turn_id = Some(turn_id);
        }
        if let Some(item_seq) = write.item_seq {
            checkpoint.item_seq = item_seq;
        }
        if let Some(artifacts) = write.artifacts {
            checkpoint.artifacts = artifacts.to_vec();
        }
        if let Some(report) = write.report {
            checkpoint.report = Some(report.clone());
        }
        if let Some(goal) = write.goal {
            checkpoint.goal = Some(goal.to_owned());
        }
        if let Some(constraints) = write.constraints {
            checkpoint.constraints = constraints.to_vec();
        }
        checkpoint.updated_at = now();
        Ok(checkpoint.clone())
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

    /// issue #190：断点是**列级 patch**——三个写入者互不覆盖。
    #[tokio::test]
    async fn checkpoints_patch_columns_without_losing_earlier_writes() {
        let store = MemorySubAgentStore::new();
        let parent = ThreadId::now();
        store
            .register(new("sa-cp", ThreadId::now(), parent), 3)
            .await
            .unwrap();
        assert!(store.checkpoint("sa-cp").await.unwrap().is_none());

        // 1) report_to 写报告 + 产物
        let report = roostbot_core::SubAgentReport {
            summary: "PE 24x".to_owned(),
            artifacts: vec!["reports/600519.md".to_owned()],
            findings: vec!["毛利率下滑".to_owned()],
            status: "completed".to_owned(),
        };
        let saved = store
            .save_checkpoint("sa-cp", CheckpointWrite::report(&report))
            .await
            .unwrap();
        assert_eq!(
            saved.report.as_ref().map(|r| r.summary.as_str()),
            Some("PE 24x")
        );
        assert_eq!(saved.artifacts, ["reports/600519.md"]);

        // 2) watcher 写水位：报告不能被抹掉
        let turn_id = TurnId::now();
        let saved = store
            .save_checkpoint("sa-cp", CheckpointWrite::watermark(turn_id, 42))
            .await
            .unwrap();
        assert_eq!(saved.turn_id, Some(turn_id));
        assert_eq!(saved.item_seq, 42);
        assert_eq!(
            saved.report.as_ref().map(|r| r.summary.as_str()),
            Some("PE 24x")
        );

        // 3) update 写目标/约束：前两列仍然在
        let constraints = vec!["只用公开数据".to_owned()];
        let saved = store
            .save_checkpoint(
                "sa-cp",
                CheckpointWrite {
                    goal: Some("补一个 DCF"),
                    constraints: Some(constraints.as_slice()),
                    ..CheckpointWrite::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(saved.goal.as_deref(), Some("补一个 DCF"));
        assert_eq!(saved.constraints, ["只用公开数据"]);
        assert_eq!(saved.item_seq, 42);
        assert_eq!(saved.artifacts, ["reports/600519.md"]);

        // 摘掉登记行 → 断点跟着走（PG 侧是 on delete cascade）。
        assert!(store.remove("sa-cp").await.unwrap());
        assert!(store.checkpoint("sa-cp").await.unwrap().is_none());
    }

    /// issue #190：新回合开始时上一回合的报告要清掉，但任务契约（goal/constraints）留着。
    #[tokio::test]
    async fn reopen_clears_the_previous_report_but_keeps_the_contract() {
        let store = MemorySubAgentStore::new();
        let parent = ThreadId::now();
        store
            .register(new("sa-r", ThreadId::now(), parent), 3)
            .await
            .unwrap();
        let report = roostbot_core::SubAgentReport::new("A 回合的结论");
        store
            .save_checkpoint("sa-r", CheckpointWrite::report(&report))
            .await
            .unwrap();
        let constraints = vec!["只用公开数据".to_owned()];
        store
            .save_checkpoint(
                "sa-r",
                CheckpointWrite {
                    goal: Some("补一个 DCF"),
                    constraints: Some(constraints.as_slice()),
                    ..CheckpointWrite::default()
                },
            )
            .await
            .unwrap();
        store
            .finish("sa-r", SubAgentStatus::Completed, Some("A 回合的结论"))
            .await
            .unwrap();

        store
            .reopen("sa-r", RunId::now(), TurnId::now(), 3)
            .await
            .unwrap();

        let checkpoint = store.checkpoint("sa-r").await.unwrap().unwrap();
        assert!(checkpoint.report.is_none(), "上一回合的报告必须清掉");
        assert!(checkpoint.artifacts.is_empty(), "上一回合的产物清单一起清");
        assert_eq!(
            checkpoint.goal.as_deref(),
            Some("补一个 DCF"),
            "目标跨回合有效"
        );
        assert_eq!(checkpoint.constraints, ["只用公开数据"], "约束跨回合有效");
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

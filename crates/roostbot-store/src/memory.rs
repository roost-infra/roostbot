//! 内存实现：契约测试与本地无数据库模式用。
//!
//! 语义与 Postgres 实现保持一致：
//! - `create` 幂等；
//! - `ItemUpserted` 按 `(thread_id, item_id)` 原地替换，**不改变 seq**
//!   （对应数据库里 seq 只在首次插入时分配）；
//! - `TurnFinished` 只改状态；
//! - `begin_run` 用每线程的"在跑集合"挡并发，对应数据库的部分唯一索引；
//! - `ensure_home` 用一把锁串行化"查 → 插"，对应数据库的
//!   `workspaces_one_home_per_user` 部分唯一索引。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId, WorkspaceId};
use roostbot_protocol::{Item, Thread, Turn, Workspace};

use crate::{StoreError, StoredThread, ThreadEvent, ThreadStore, WorkspaceStore};

#[derive(Debug, Default)]
pub struct MemoryThreadStore {
    threads: Mutex<HashMap<ThreadId, MemoryThread>>,
}

#[derive(Debug, Default)]
struct MemoryThread {
    thread: Option<Thread>,
    /// 线程所有者；`create` 首次写入后不再改变（对应 PG 的 `on conflict` 只刷新时间）。
    owner: Option<String>,
    turns: Vec<Turn>,
    items: Vec<Item>,
    /// 每个线程的 seq 计数器（无空洞）。
    next_seq: u64,
    /// 在跑的 run（同一线程只允许一个）。
    running: Option<RunId>,
}

impl MemoryThreadStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ThreadStore for MemoryThreadStore {
    async fn create(&self, thread: Thread, user_id: &str) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread.id).or_default();
        // 已存在时保留原来的 owner（与 PG 的 `on conflict … do update` 一致）。
        if entry.owner.is_none() {
            entry.owner = Some(user_id.to_owned());
        }
        // 已存在时保留原来的 title（POST 只带 id，不带 title）。
        match entry.thread.as_mut() {
            Some(existing) if thread.title.is_none() => {
                existing.parent_thread_id = thread.parent_thread_id;
            }
            _ => entry.thread = Some(thread),
        }
        Ok(())
    }

    async fn load(&self, thread_id: ThreadId) -> Result<StoredThread, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get(&thread_id)
            .ok_or(StoreError::NotFound(thread_id))?;
        Ok(StoredThread {
            thread: entry.thread.clone(),
            turns: entry.turns.clone(),
            items: entry.items.clone(),
        })
    }

    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread_id).or_default();
        match event {
            ThreadEvent::TurnStarted(turn) => {
                if let Some(existing) = entry
                    .turns
                    .iter_mut()
                    .find(|existing| existing.id == turn.id)
                {
                    *existing = turn;
                } else {
                    entry.turns.push(turn);
                }
            }
            ThreadEvent::ItemUpserted { item, .. } => {
                if let Some(existing) = entry
                    .items
                    .iter_mut()
                    .find(|existing| existing.id == item.id)
                {
                    // seq 是首次插入时分配的，更新不改它。
                    let seq = existing.seq;
                    *existing = item;
                    existing.seq = seq;
                } else {
                    entry.next_seq += 1;
                    let mut item = item;
                    item.seq = Some(entry.next_seq);
                    entry.items.push(item);
                }
            }
            ThreadEvent::TurnFinished {
                turn_id, status, ..
            } => {
                if let Some(turn) = entry.turns.iter_mut().find(|turn| turn.id == turn_id) {
                    turn.status = status;
                }
                entry.running = None;
            }
        }
        Ok(())
    }

    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads
            .values()
            .filter_map(|entry| entry.thread.clone())
            .take(limit)
            .collect())
    }

    async fn begin_run(&self, thread_id: ThreadId, run_id: RunId) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread_id).or_default();
        if let Some(running) = entry.running {
            return Err(StoreError::Conflict(format!(
                "线程已有在跑的回合: {running}"
            )));
        }
        entry.running = Some(run_id);
        Ok(())
    }
    async fn set_settings(
        &self,
        thread_id: ThreadId,
        settings: roostbot_protocol::item::ThreadSettings,
    ) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get_mut(&thread_id)
            .ok_or(StoreError::NotFound(thread_id))?;
        if let Some(thread) = entry.thread.as_mut() {
            thread.settings = settings;
        }
        Ok(())
    }

    async fn owner(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
        Ok(self
            .threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .and_then(|entry| entry.owner.clone()))
    }
}

// ---------------------------------------------------------------- 工作区

/// 契约要求 RFC 3339（UTC，毫秒）。Postgres 实现由 SQL 产出同样的形状。
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Debug, Default)]
pub struct MemoryWorkspaceStore {
    workspaces: Mutex<HashMap<WorkspaceId, Workspace>>,
}

impl MemoryWorkspaceStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 该用户是否已经有 `home`（部分唯一索引的内存等价物）。
    fn home_of(workspaces: &HashMap<WorkspaceId, Workspace>, user_id: &str) -> Option<Workspace> {
        workspaces
            .values()
            .find(|workspace| workspace.owner_id == user_id && workspace.name == "home")
            .cloned()
    }
}

#[async_trait]
impl WorkspaceStore for MemoryWorkspaceStore {
    async fn create(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        if workspaces.contains_key(&workspace.id) {
            return Err(StoreError::Conflict(format!(
                "工作区已存在: {}",
                workspace.id
            )));
        }
        if workspace.name == "home" && Self::home_of(&workspaces, &workspace.owner_id).is_some() {
            return Err(StoreError::Conflict(format!(
                "用户 {} 已经有 home 工作区",
                workspace.owner_id
            )));
        }
        let now = now_rfc3339();
        let stored = Workspace {
            created_at: now.clone(),
            updated_at: now,
            ..workspace
        };
        workspaces.insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn get(&self, workspace_id: WorkspaceId) -> Result<Option<Workspace>, StoreError> {
        let workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        Ok(workspaces.get(&workspace_id).cloned())
    }

    async fn list(&self, user_id: &str, limit: usize) -> Result<Vec<Workspace>, StoreError> {
        let workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let mut owned: Vec<Workspace> = workspaces
            .values()
            .filter(|workspace| workspace.owner_id == user_id)
            .cloned()
            .collect();
        // 与 SQL 的 `order by updated_at desc, id desc` 一致。
        owned.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then(right.id.cmp(&left.id))
        });
        owned.truncate(limit);
        Ok(owned)
    }

    async fn update(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let existing = workspaces
            .get_mut(&workspace.id)
            .ok_or(StoreError::WorkspaceNotFound(workspace.id))?;
        if existing.owner_id != workspace.owner_id {
            return Err(StoreError::WorkspaceNotFound(workspace.id));
        }
        // root_path / created_at 不可改：前者是文件边界，后者是事实。
        existing.name = workspace.name;
        existing.description = workspace.description;
        existing.access = workspace.access;
        existing.status = workspace.status;
        existing.updated_at = now_rfc3339();
        Ok(existing.clone())
    }

    async fn delete(&self, workspace_id: WorkspaceId, user_id: &str) -> Result<bool, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let owns = workspaces
            .get(&workspace_id)
            .is_some_and(|workspace| workspace.owner_id == user_id);
        if owns {
            workspaces.remove(&workspace_id);
        }
        Ok(owns)
    }

    async fn ensure_home(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        if let Some(existing) = Self::home_of(&workspaces, &workspace.owner_id) {
            return Ok(existing);
        }
        let now = now_rfc3339();
        let stored = Workspace {
            name: "home".to_owned(),
            created_at: now.clone(),
            updated_at: now,
            ..workspace
        };
        workspaces.insert(stored.id, stored.clone());
        Ok(stored)
    }
}

#[cfg(test)]
mod seq_tests {
    use super::*;
    use roostbot_core::{TurnId, WorkspaceId};
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::{ItemKind, ItemStatus, Thread, TurnStatus};

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            workspace_id: WorkspaceId::now(),
            title: None,
            parent_thread_id: None,
            settings: ThreadSettings::default(),
            updated_at: "2026-11-26T00:00:00Z".to_owned(),
        }
    }

    async fn store_with_thread() -> (MemoryThreadStore, ThreadId, RunId, TurnId) {
        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        store.create(thread(thread_id), "u1").await.unwrap();
        store.begin_run(thread_id, run_id).await.unwrap();
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(roostbot_protocol::Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .unwrap();
        (store, thread_id, run_id, turn_id)
    }

    fn message(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: roostbot_core::ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq: None,
            kind: ItemKind::UserMessage {
                text: text.to_owned(),
            },
        }
    }

    #[tokio::test]
    async fn seq_is_gapless_and_stable_across_upsert() {
        let (store, thread_id, run_id, turn_id) = store_with_thread().await;

        let first = message(turn_id, "一");
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: first.clone(),
                },
            )
            .await
            .unwrap();
        let second = message(turn_id, "二");
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: second,
                },
            )
            .await
            .unwrap();

        let stored = store.load(thread_id).await.unwrap();
        assert_eq!(
            stored.items.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![Some(1), Some(2)],
            "seq 必须从 1 开始、无空洞"
        );

        // 更新第一条：seq 不变，不会消耗新序号
        let mut updated = first;
        if let ItemKind::UserMessage { text } = &mut updated.kind {
            text.push_str("（改）");
        }
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: updated,
                },
            )
            .await
            .unwrap();
        let stored = store.load(thread_id).await.unwrap();
        assert_eq!(stored.items.len(), 2);
        assert_eq!(stored.items[0].seq, Some(1), "upsert 不该消耗新序号");
    }

    #[tokio::test]
    async fn second_run_on_same_thread_conflicts() {
        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        store.create(thread(thread_id), "u1").await.unwrap();
        store.begin_run(thread_id, RunId::now()).await.unwrap();

        let err = store.begin_run(thread_id, RunId::now()).await.unwrap_err();
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "同线程第二个回合应冲突"
        );

        // 回合结束后可以再抢
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id: RunId::now(),
                    turn_id: TurnId::now(),
                    status: TurnStatus::Completed,
                },
            )
            .await
            .unwrap();
        assert!(store.begin_run(thread_id, RunId::now()).await.is_ok());
    }
}

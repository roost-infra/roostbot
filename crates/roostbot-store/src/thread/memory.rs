//! 线程存储的内存实现：契约测试与本地无数据库模式用。
//!
//! 语义与 Postgres 实现保持一致：
//! - `create` 幂等；
//! - `ItemUpserted` 按 `(thread_id, item_id)` 原地替换，**不改变 seq**
//!   （对应数据库里 seq 只在首次插入时分配）；
//! - `TurnFinished` 只改状态；
//! - `begin_run` 用每线程的"在跑集合"挡并发，对应数据库的部分唯一索引。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Item, Thread, Turn};
use uuid::Uuid;

use super::{ThreadEvent, ThreadStore};
use crate::{StoreError, StoredThread};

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
    /// `stamp_bot` 真正写到的次数（测试用：`Once` 的第二次不该再写）。
    stamps: usize,
}

impl MemoryThreadStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试用：这条线程被盖过几次身份（对应 SQL 的 `rows_affected` 累计）。
    ///
    /// 只对内存实现有意义——它让"legacy 线程只被盖一次"可以断言成计数，
    /// 而不是间接观察 `bot_id` 有没有变（变了也可能被覆盖成同一个值）。
    #[must_use]
    pub fn stamp_writes(&self, thread_id: ThreadId) -> usize {
        self.threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .map_or(0, |entry| entry.stamps)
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
            _ => {
                // 整体替换时保住已有身份：对应 PG 的 `bot_id = coalesce(...)`。
                let mut incoming = thread;
                if incoming.bot_id.is_none() {
                    incoming.bot_id = entry.thread.as_ref().and_then(|existing| existing.bot_id);
                }
                entry.thread = Some(incoming);
            }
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

    async fn list_children(
        &self,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<Thread>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let mut children: Vec<Thread> = threads
            .values()
            .filter(|entry| entry.owner.as_deref() == Some(user_id))
            .filter_map(|entry| entry.thread.clone())
            .filter(|thread| thread.parent_thread_id.is_some())
            .filter(|thread| parent.is_none_or(|parent| thread.parent_thread_id == Some(parent)))
            .collect();
        // 与 PG 的 `order by updated_at desc` 一致；同时间戳按 id 稳定排序。
        children.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.to_string().cmp(&left.id.to_string()))
        });
        children.truncate(limit);
        Ok(children)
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

    async fn stamp_bot(
        &self,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let Some(entry) = threads.get_mut(&thread_id) else {
            return Ok(false);
        };
        let mut thread = entry.thread.take().unwrap_or_else(|| Thread {
            id: thread_id,
            workspace_id: roostbot_core::WorkspaceId::default(),
            title: None,
            parent_thread_id: None,
            bot_id: None,
            settings: roostbot_protocol::item::ThreadSettings::default(),
            updated_at: String::new(),
        });
        // 与 SQL 的 `where bot_id is null` 一一对应：已经带身份的线程不再写。
        if thread.bot_id.is_some() && !force {
            entry.thread = Some(thread);
            return Ok(false);
        }
        thread.bot_id = Some(roostbot_core::BotId::from_uuid(bot_id));
        entry.thread = Some(thread);
        entry.stamps += 1;
        Ok(true)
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
            bot_id: None,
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

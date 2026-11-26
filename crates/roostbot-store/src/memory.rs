//! 内存实现：契约测试与本地无数据库模式用。
//!
//! 语义与 Postgres 实现保持一致：
//! - `create` 幂等；
//! - `ItemUpserted` 按 `(thread_id, item_id)` 原地替换，**不改变顺序**
//!   （对应数据库里 position 只在首次插入时分配）；
//! - `TurnFinished` 只改状态。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_core::ThreadId;
use roostbot_protocol::{Item, Thread, Turn};

use crate::{StoreError, StoredThread, ThreadEvent, ThreadStore};

#[derive(Debug, Default)]
pub struct MemoryThreadStore {
    threads: Mutex<HashMap<ThreadId, MemoryThread>>,
}

#[derive(Debug, Default)]
struct MemoryThread {
    thread: Option<Thread>,
    turns: Vec<Turn>,
    items: Vec<Item>,
}

impl MemoryThreadStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ThreadStore for MemoryThreadStore {
    async fn create(&self, thread: Thread, _user_id: &str) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread.id).or_default();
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
                    *existing = item;
                } else {
                    entry.items.push(item);
                }
            }
            ThreadEvent::TurnFinished {
                turn_id, status, ..
            } => {
                if let Some(turn) = entry.turns.iter_mut().find(|turn| turn.id == turn_id) {
                    turn.status = status;
                }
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
}

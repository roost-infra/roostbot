//! 线程元数据的内存实现：契约测试与无数据库模式。
//!
//! 语义与 PG 实现保持一致：
//! - 反馈 / 已读 / 市场观察按 `(thread_id, user_id)` 覆盖；
//! - 已读游标只前进不后退；
//! - 到期唤醒的认领与置 `fired` 在同一个锁内完成（对应 PG 的 `for update skip locked`）。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::ThreadId;
use uuid::Uuid;

use super::{
    Feedback, NewFeedback, NewWakeup, ThreadMetaStore, ThreadMetaStoreError, Wakeup, WakeupStatus,
};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Debug, Default)]
struct MemoryMeta {
    feedback: HashMap<(ThreadId, String), Feedback>,
    seen: HashMap<(ThreadId, String), u64>,
    wakeups: HashMap<Uuid, Wakeup>,
    market_watch: HashMap<(ThreadId, String), Vec<String>>,
}

#[derive(Debug, Default)]
pub struct MemoryThreadMetaStore {
    inner: Mutex<MemoryMeta>,
}

impl MemoryThreadMetaStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ThreadMetaStore for MemoryThreadMetaStore {
    async fn feedback(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Option<Feedback>, ThreadMetaStoreError> {
        Ok(self
            .inner
            .lock()
            .expect("元数据存储锁未被毒化")
            .feedback
            .get(&(thread_id, user_id.to_owned()))
            .cloned())
    }

    async fn set_feedback(&self, feedback: NewFeedback) -> Result<Feedback, ThreadMetaStoreError> {
        let mut inner = self.inner.lock().expect("元数据存储锁未被毒化");
        let key = (feedback.thread_id, feedback.user_id.clone());
        let created_at = inner
            .feedback
            .get(&key)
            .map_or_else(now, |existing| existing.created_at.clone());
        let stored = Feedback {
            thread_id: feedback.thread_id,
            user_id: feedback.user_id,
            rating: feedback.rating,
            comment: feedback.comment,
            item_id: feedback.item_id,
            created_at,
            updated_at: now(),
        };
        inner.feedback.insert(key, stored.clone());
        Ok(stored)
    }

    async fn delete_feedback(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<bool, ThreadMetaStoreError> {
        Ok(self
            .inner
            .lock()
            .expect("元数据存储锁未被毒化")
            .feedback
            .remove(&(thread_id, user_id.to_owned()))
            .is_some())
    }

    async fn seen(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Option<u64>, ThreadMetaStoreError> {
        Ok(self
            .inner
            .lock()
            .expect("元数据存储锁未被毒化")
            .seen
            .get(&(thread_id, user_id.to_owned()))
            .copied())
    }

    async fn set_seen(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        last_seen_item_seq: u64,
    ) -> Result<(), ThreadMetaStoreError> {
        let mut inner = self.inner.lock().expect("元数据存储锁未被毒化");
        let entry = inner
            .seen
            .entry((thread_id, user_id.to_owned()))
            .or_insert(0);
        *entry = (*entry).max(last_seen_item_seq);
        Ok(())
    }

    async fn arm_wakeup(&self, wakeup: NewWakeup) -> Result<Wakeup, ThreadMetaStoreError> {
        let stored = Wakeup {
            id: wakeup.id,
            thread_id: wakeup.thread_id,
            user_id: wakeup.user_id,
            fire_at: wakeup.fire_at,
            prompt: wakeup.prompt,
            status: WakeupStatus::Pending,
            created_at: now(),
        };
        self.inner
            .lock()
            .expect("元数据存储锁未被毒化")
            .wakeups
            .insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn list_wakeups(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<Wakeup>, ThreadMetaStoreError> {
        let inner = self.inner.lock().expect("元数据存储锁未被毒化");
        let mut found: Vec<Wakeup> = inner
            .wakeups
            .values()
            .filter(|wakeup| wakeup.thread_id == thread_id && wakeup.user_id == user_id)
            .cloned()
            .collect();
        found.sort_by(|left, right| left.fire_at.cmp(&right.fire_at));
        Ok(found)
    }

    async fn cancel_wakeups(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        ids: Option<&[Uuid]>,
        all: bool,
    ) -> Result<u64, ThreadMetaStoreError> {
        let mut inner = self.inner.lock().expect("元数据存储锁未被毒化");
        let mut cancelled = 0_u64;
        for wakeup in inner.wakeups.values_mut() {
            if wakeup.thread_id != thread_id
                || wakeup.user_id != user_id
                || wakeup.status != WakeupStatus::Pending
            {
                continue;
            }
            let selected = all || ids.is_some_and(|ids| ids.contains(&wakeup.id));
            if selected {
                wakeup.status = WakeupStatus::Cancelled;
                cancelled += 1;
            }
        }
        Ok(cancelled)
    }

    async fn claim_due_wakeups(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Wakeup>, ThreadMetaStoreError> {
        let mut inner = self.inner.lock().expect("元数据存储锁未被毒化");
        let mut due: Vec<Wakeup> = inner
            .wakeups
            .values()
            .filter(|wakeup| wakeup.status == WakeupStatus::Pending)
            .filter(|wakeup| is_due(&wakeup.fire_at, now))
            .cloned()
            .collect();
        due.sort_by(|left, right| left.fire_at.cmp(&right.fire_at));
        due.truncate(limit);
        for wakeup in &due {
            if let Some(stored) = inner.wakeups.get_mut(&wakeup.id) {
                stored.status = WakeupStatus::Fired;
            }
        }
        Ok(due)
    }

    async fn market_watch(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<String>, ThreadMetaStoreError> {
        Ok(self
            .inner
            .lock()
            .expect("元数据存储锁未被毒化")
            .market_watch
            .get(&(thread_id, user_id.to_owned()))
            .cloned()
            .unwrap_or_default())
    }

    async fn set_market_watch(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        symbols: &[String],
    ) -> Result<(), ThreadMetaStoreError> {
        self.inner
            .lock()
            .expect("元数据存储锁未被毒化")
            .market_watch
            .insert((thread_id, user_id.to_owned()), symbols.to_vec());
        Ok(())
    }
}

/// 到期判定：解析失败的行**不算**到期（坏数据不该触发回合）。
fn is_due(raw: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(raw)
        .map(|fire_at| fire_at.with_timezone(&Utc) <= now)
        .unwrap_or(false)
}

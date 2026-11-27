//! 收件箱的内存实现：契约测试与无数据库模式用。
//!
//! 原子 claim 与 PG 的行锁一一对应：一把 `Mutex` 包住"挑行 + 改状态"，
//! 所以两个任务同时 claim 同一条时只有一个拿到结果。

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::{ItemId, RunId, ThreadId};

use super::{InboxItem, InboxKind, InboxStatus, InboxStore, NewInboxItem};
use crate::StoreError;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Debug, Default)]
pub struct MemoryInboxStore {
    rows: Mutex<Vec<InboxItem>>,
}

impl MemoryInboxStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试/运维用：全部行（含已消费），按 `created_at, id`。
    #[must_use]
    pub fn all(&self) -> Vec<InboxItem> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化").clone();
        rows.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        rows
    }
}

#[async_trait]
impl InboxStore for MemoryInboxStore {
    async fn append(&self, new: NewInboxItem<'_>) -> Result<InboxItem, StoreError> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化");
        // 幂等：同线程 + 同 key 直接返回第一次的行（连 id 都一样）。
        if let Some(key) = new.idempotency_key
            && let Some(existing) = rows.iter().find(|row| {
                row.thread_id == new.thread_id && row.idempotency_key.as_deref() == Some(key)
            })
        {
            return Ok(existing.clone());
        }
        let row = InboxItem {
            id: new.id,
            thread_id: new.thread_id,
            user_id: new.user_id.to_owned(),
            run_id: new.run_id,
            kind: new.kind,
            content: new.content.to_owned(),
            attachments: new.attachments.to_vec(),
            status: InboxStatus::Pending,
            idempotency_key: new.idempotency_key.map(str::to_owned),
            created_at: now(),
            claimed_at: None,
        };
        rows.push(row.clone());
        Ok(row)
    }

    async fn claim_steering(&self, run_id: RunId) -> Result<Vec<InboxItem>, StoreError> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化");
        let stamp = now();
        let mut claimed: Vec<InboxItem> = rows
            .iter_mut()
            .filter(|row| {
                row.status == InboxStatus::Pending
                    && row.kind == InboxKind::Steer
                    && row.run_id == Some(run_id)
            })
            .map(|row| {
                row.status = InboxStatus::Claimed;
                row.claimed_at = Some(stamp.clone());
                row.clone()
            })
            .collect();
        claimed.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(claimed)
    }

    async fn claim_next_queued(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<InboxItem>, StoreError> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化");
        let Some(index) = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.thread_id == thread_id && row.status == InboxStatus::Pending)
            .min_by(|(_, left), (_, right)| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            })
            .map(|(index, _)| index)
        else {
            return Ok(None);
        };
        let stamp = now();
        let row = &mut rows[index];
        row.status = InboxStatus::Claimed;
        row.claimed_at = Some(stamp);
        Ok(Some(row.clone()))
    }

    async fn cancel(&self, thread_id: ThreadId, id: ItemId) -> Result<bool, StoreError> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化");
        let Some(row) = rows
            .iter_mut()
            .find(|row| row.id == id && row.thread_id == thread_id)
        else {
            return Ok(false);
        };
        if row.status != InboxStatus::Pending {
            return Ok(false);
        }
        row.status = InboxStatus::Cancelled;
        Ok(true)
    }

    async fn deliver(&self, id: ItemId) -> Result<bool, StoreError> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化");
        let Some(row) = rows.iter_mut().find(|row| row.id == id) else {
            return Ok(false);
        };
        if row.status != InboxStatus::Claimed {
            return Ok(false);
        }
        row.status = InboxStatus::Delivered;
        Ok(true)
    }

    async fn requeue(&self, id: ItemId) -> Result<bool, StoreError> {
        let mut rows = self.rows.lock().expect("收件箱表的锁未被毒化");
        let Some(row) = rows.iter_mut().find(|row| row.id == id) else {
            return Ok(false);
        };
        if row.status != InboxStatus::Claimed {
            return Ok(false);
        }
        row.status = InboxStatus::Pending;
        row.claimed_at = None;
        Ok(true)
    }

    async fn list_pending(&self, thread_id: ThreadId) -> Result<Vec<InboxItem>, StoreError> {
        let mut rows: Vec<InboxItem> = self
            .rows
            .lock()
            .expect("收件箱表的锁未被毒化")
            .iter()
            .filter(|row| row.thread_id == thread_id && row.status == InboxStatus::Pending)
            .cloned()
            .collect();
        rows.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_item<'a>(
        id: ItemId,
        thread: ThreadId,
        kind: InboxKind,
        content: &'a str,
        run: Option<RunId>,
        key: Option<&'a str>,
    ) -> NewInboxItem<'a> {
        NewInboxItem {
            id,
            thread_id: thread,
            user_id: "user-a",
            run_id: run,
            kind,
            content,
            attachments: &[],
            idempotency_key: key,
        }
    }

    #[tokio::test]
    async fn pending_list_keeps_arrival_order() {
        let store = MemoryInboxStore::new();
        let thread = ThreadId::now();
        let first = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Queue,
                "一",
                None,
                None,
            ))
            .await
            .unwrap();
        let second = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Queue,
                "二",
                None,
                None,
            ))
            .await
            .unwrap();
        let list = store.list_pending(thread).await.unwrap();
        assert_eq!(
            list.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![first.id, second.id]
        );
        assert!(list.iter().all(|row| row.status == InboxStatus::Pending));
    }

    #[tokio::test]
    async fn steering_claim_takes_the_whole_batch_once() {
        let store = MemoryInboxStore::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        let first = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Steer,
                "再去看看资产负债表",
                Some(run),
                None,
            ))
            .await
            .unwrap();
        let second = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Steer,
                "顺便算一下负债率",
                Some(run),
                None,
            ))
            .await
            .unwrap();
        // 别的 run 的 steer 不该被取走。
        let other = RunId::now();
        store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Steer,
                "别的回合",
                Some(other),
                None,
            ))
            .await
            .unwrap();

        let claimed = store.claim_steering(run).await.unwrap();
        assert_eq!(claimed.len(), 2);
        assert_eq!(
            claimed.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![first.id, second.id],
            "按 created_at 顺序取走"
        );
        assert!(
            store.claim_steering(run).await.unwrap().is_empty(),
            "只能取走一次"
        );
        assert_eq!(
            store.list_pending(thread).await.unwrap().len(),
            1,
            "别的 run 的还在"
        );
    }

    #[tokio::test]
    async fn concurrent_claim_only_one_wins() {
        let store = MemoryInboxStore::new();
        let thread = ThreadId::now();
        let item = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Queue,
                "排队",
                None,
                None,
            ))
            .await
            .unwrap();

        let store = std::sync::Arc::new(store);
        let left = tokio::spawn({
            let store = store.clone();
            async move { store.claim_next_queued(thread).await.unwrap() }
        });
        let right = tokio::spawn({
            let store = store.clone();
            async move { store.claim_next_queued(thread).await.unwrap() }
        });
        let (left, right) = tokio::join!(left, right);
        let left = left.expect("任务不应 panic");
        let right = right.expect("任务不应 panic");
        let winners: Vec<InboxItem> = [left, right].into_iter().flatten().collect();
        assert_eq!(winners.len(), 1, "同一条只能被一个任务取走");
        assert_eq!(winners[0].id, item.id);
        assert!(store.list_pending(thread).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancel_only_affects_pending() {
        let store = MemoryInboxStore::new();
        let thread = ThreadId::now();
        let item = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Steer,
                "撤销我",
                Some(RunId::now()),
                None,
            ))
            .await
            .unwrap();

        // 已 claim 的不能撤销（校验顺序：先 claim 再 cancel）。
        let store = std::sync::Arc::new(store);
        let claimed = store.claim_steering(item.run_id.unwrap()).await.unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(
            !store.cancel(thread, item.id).await.unwrap(),
            "claimed 不可撤销"
        );
        assert!(store.requeue(item.id).await.unwrap());
        assert!(
            store.cancel(thread, item.id).await.unwrap(),
            "pending 可撤销"
        );
        assert!(
            !store.cancel(thread, item.id).await.unwrap(),
            "取消是幂等的 false"
        );
        assert!(
            store
                .claim_steering(item.run_id.unwrap())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn idempotency_key_replay_returns_the_same_row() {
        let store = MemoryInboxStore::new();
        let thread = ThreadId::now();
        let first = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Steer,
                "一次",
                Some(RunId::now()),
                Some("key-1"),
            ))
            .await
            .unwrap();
        let replay = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Steer,
                "重放",
                Some(RunId::now()),
                Some("key-1"),
            ))
            .await
            .unwrap();
        assert_eq!(replay.id, first.id, "同 key 重放返回同一行");
        assert_eq!(replay.content, "一次");
        assert_eq!(store.list_pending(thread).await.unwrap().len(), 1);

        // 不带 key 的两条不会互相去重。
        for _ in 0..2 {
            store
                .append(new_item(
                    ItemId::now(),
                    thread,
                    InboxKind::Queue,
                    "无 key",
                    None,
                    None,
                ))
                .await
                .unwrap();
        }
        assert_eq!(store.list_pending(thread).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn deliver_and_requeue_move_between_states() {
        let store = MemoryInboxStore::new();
        let thread = ThreadId::now();
        let item = store
            .append(new_item(
                ItemId::now(),
                thread,
                InboxKind::Queue,
                "边界",
                None,
                None,
            ))
            .await
            .unwrap();
        let claimed = store.claim_next_queued(thread).await.unwrap().unwrap();
        assert_eq!(claimed.id, item.id);
        assert_eq!(claimed.status, InboxStatus::Claimed);
        assert!(store.deliver(item.id).await.unwrap());
        assert!(!store.deliver(item.id).await.unwrap(), "只能 deliver 一次");
        assert!(!store.requeue(item.id).await.unwrap(), "delivered 不再回滚");
        assert!(store.list_pending(thread).await.unwrap().is_empty());
    }
}

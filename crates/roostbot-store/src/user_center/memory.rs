//! 用户中心（进阶）存储的内存实现：契约测试与无数据库模式用。
//!
//! 与 Postgres 实现保持**同一套语义**（重复 symbol 冲突、自选股条目幂等、
//! 越权不区分"不存在"、排序规则），差异只在存储介质：这里用 `Vec` 线性扫描，
//! 量级是"一个人的几张表"，不需要索引。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use uuid::Uuid;

use super::{
    HoldingPatch, HoldingRecord, NewHolding, NewPushDevice, NewThreadEvent, PushDeviceRecord,
    ThreadEventRecord, UserCenterError, UserCenterStore, WatchlistItemRecord, WatchlistRecord,
};

#[derive(Debug, Default)]
pub struct MemoryUserCenterStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    holdings: Vec<(String, HoldingRecord)>,
    watchlists: Vec<(String, WatchlistRecord)>,
    items: Vec<WatchlistItemRecord>,
    events: Vec<(String, ThreadEventRecord)>,
    next_event_id: i64,
    avatars: HashMap<String, String>,
    /// `(user_id, token_sha256, token_sealed, record)`：与 Postgres 的唯一索引同义。
    push_devices: Vec<(String, String, Vec<u8>, PushDeviceRecord)>,
}

impl MemoryUserCenterStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_id() -> String {
    Uuid::now_v7().to_string()
}

const fn not_found() -> UserCenterError {
    UserCenterError::HoldingNotFound
}

/// 排序键：`position` 升序，再按 `created_at`、`id`（与 Postgres 的
/// `order by position, created_at, id` 一致，保证两端测试断言相同）。
fn sort_items(items: &mut [WatchlistItemRecord]) {
    items.sort_by(|left, right| {
        (left.position, &left.created_at, &left.id).cmp(&(
            right.position,
            &right.created_at,
            &right.id,
        ))
    });
}

fn sort_watchlists(watchlists: &mut [WatchlistRecord]) {
    watchlists.sort_by(|left, right| {
        (left.position, &left.created_at, &left.id).cmp(&(
            right.position,
            &right.created_at,
            &right.id,
        ))
    });
}

#[async_trait]
impl UserCenterStore for MemoryUserCenterStore {
    async fn list_holdings(&self, user_id: &str) -> Result<Vec<HoldingRecord>, UserCenterError> {
        let inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        Ok(inner
            .holdings
            .iter()
            .filter(|(owner, _)| owner == user_id)
            .map(|(_, holding)| holding.clone())
            .collect())
    }

    async fn create_holding(
        &self,
        user_id: &str,
        new: NewHolding,
    ) -> Result<HoldingRecord, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        if inner
            .holdings
            .iter()
            .any(|(owner, holding)| owner == user_id && holding.symbol == new.symbol)
        {
            return Err(UserCenterError::HoldingExists { symbol: new.symbol });
        }
        let now = now_rfc3339();
        let record = HoldingRecord {
            id: new_id(),
            symbol: new.symbol,
            shares: new.shares,
            cost_basis: new.cost_basis,
            currency: new.currency,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.holdings.push((user_id.to_owned(), record.clone()));
        Ok(record)
    }

    async fn update_holding(
        &self,
        user_id: &str,
        holding_id: &str,
        patch: HoldingPatch,
    ) -> Result<HoldingRecord, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        // 改 symbol 撞到同一用户的另一条持仓 → 与创建同样的 409。
        if let Some(symbol) = &patch.symbol
            && inner.holdings.iter().any(|(owner, holding)| {
                owner == user_id && holding.symbol == *symbol && holding.id != holding_id
            })
        {
            return Err(UserCenterError::HoldingExists {
                symbol: symbol.clone(),
            });
        }
        let record = inner
            .holdings
            .iter_mut()
            .find(|(owner, holding)| owner == user_id && holding.id == holding_id)
            .map(|(_, holding)| holding)
            .ok_or_else(not_found)?;
        if let Some(symbol) = patch.symbol {
            record.symbol = symbol;
        }
        if let Some(shares) = patch.shares {
            record.shares = shares;
        }
        if let Some(cost_basis) = patch.cost_basis {
            record.cost_basis = cost_basis;
        }
        if let Some(currency) = patch.currency {
            record.currency = currency;
        }
        record.updated_at = now_rfc3339();
        Ok(record.clone())
    }

    async fn delete_holding(
        &self,
        user_id: &str,
        holding_id: &str,
    ) -> Result<bool, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let before = inner.holdings.len();
        inner
            .holdings
            .retain(|(owner, holding)| !(owner == user_id && holding.id == holding_id));
        Ok(inner.holdings.len() != before)
    }

    async fn list_watchlists(
        &self,
        user_id: &str,
    ) -> Result<Vec<WatchlistRecord>, UserCenterError> {
        let inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let mut watchlists: Vec<WatchlistRecord> = inner
            .watchlists
            .iter()
            .filter(|(owner, _)| owner == user_id)
            .map(|(_, watchlist)| watchlist.clone())
            .collect();
        sort_watchlists(&mut watchlists);
        Ok(watchlists)
    }

    async fn create_watchlist(
        &self,
        user_id: &str,
        name: &str,
        position: i32,
    ) -> Result<WatchlistRecord, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let record = WatchlistRecord {
            id: new_id(),
            name: name.to_owned(),
            position,
            created_at: now_rfc3339(),
        };
        inner.watchlists.push((user_id.to_owned(), record.clone()));
        Ok(record)
    }

    async fn update_watchlist(
        &self,
        user_id: &str,
        watchlist_id: &str,
        name: Option<&str>,
        position: Option<i32>,
    ) -> Result<WatchlistRecord, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let record = inner
            .watchlists
            .iter_mut()
            .find(|(owner, watchlist)| owner == user_id && watchlist.id == watchlist_id)
            .map(|(_, watchlist)| watchlist)
            .ok_or(UserCenterError::WatchlistNotFound)?;
        if let Some(name) = name {
            name.clone_into(&mut record.name);
        }
        if let Some(position) = position {
            record.position = position;
        }
        Ok(record.clone())
    }

    async fn delete_watchlist(
        &self,
        user_id: &str,
        watchlist_id: &str,
    ) -> Result<bool, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let before = inner.watchlists.len();
        inner
            .watchlists
            .retain(|(owner, watchlist)| !(owner == user_id && watchlist.id == watchlist_id));
        if inner.watchlists.len() == before {
            return Ok(false);
        }
        inner.items.retain(|item| item.watchlist_id != watchlist_id);
        Ok(true)
    }

    async fn list_watchlist_items(
        &self,
        user_id: &str,
        watchlist_id: &str,
    ) -> Result<Vec<WatchlistItemRecord>, UserCenterError> {
        let inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        if !inner
            .watchlists
            .iter()
            .any(|(owner, watchlist)| owner == user_id && watchlist.id == watchlist_id)
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        let mut items: Vec<WatchlistItemRecord> = inner
            .items
            .iter()
            .filter(|item| item.watchlist_id == watchlist_id)
            .cloned()
            .collect();
        sort_items(&mut items);
        Ok(items)
    }

    async fn add_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        symbol: &str,
        note: Option<&str>,
        position: Option<i32>,
    ) -> Result<(WatchlistItemRecord, bool), UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        if !inner
            .watchlists
            .iter()
            .any(|(owner, watchlist)| owner == user_id && watchlist.id == watchlist_id)
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        // 幂等：已存在就原样返回，不覆盖 note / position（与 `on conflict do nothing` 一致）。
        if let Some(existing) = inner
            .items
            .iter()
            .find(|item| item.watchlist_id == watchlist_id && item.symbol == symbol)
        {
            return Ok((existing.clone(), false));
        }
        // 没给 position 就追加到末尾：与"用户点关注，新条目排最后"的直觉一致。
        let position = position.unwrap_or_else(|| {
            i32::try_from(
                inner
                    .items
                    .iter()
                    .filter(|item| item.watchlist_id == watchlist_id)
                    .count(),
            )
            .unwrap_or(i32::MAX)
        });
        let item = WatchlistItemRecord {
            id: new_id(),
            watchlist_id: watchlist_id.to_owned(),
            symbol: symbol.to_owned(),
            position,
            note: note.map(str::to_owned),
            created_at: now_rfc3339(),
        };
        inner.items.push(item.clone());
        Ok((item, true))
    }

    async fn update_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        item_id: &str,
        note: Option<Option<String>>,
        position: Option<i32>,
    ) -> Result<WatchlistItemRecord, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        if !inner
            .watchlists
            .iter()
            .any(|(owner, watchlist)| owner == user_id && watchlist.id == watchlist_id)
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        let item = inner
            .items
            .iter_mut()
            .find(|item| item.watchlist_id == watchlist_id && item.id == item_id)
            .ok_or(UserCenterError::ItemNotFound)?;
        if let Some(note) = note {
            item.note = note;
        }
        if let Some(position) = position {
            item.position = position;
        }
        Ok(item.clone())
    }

    async fn delete_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        item_id: &str,
    ) -> Result<bool, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        if !inner
            .watchlists
            .iter()
            .any(|(owner, watchlist)| owner == user_id && watchlist.id == watchlist_id)
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        let before = inner.items.len();
        inner
            .items
            .retain(|item| !(item.watchlist_id == watchlist_id && item.id == item_id));
        Ok(inner.items.len() != before)
    }

    async fn record_thread_event(&self, event: NewThreadEvent<'_>) -> Result<(), UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        inner.next_event_id += 1;
        let record = ThreadEventRecord {
            id: inner.next_event_id,
            thread_id: event.thread_id.to_owned(),
            kind: event.kind,
            payload: event.payload,
            created_at: now_rfc3339(),
        };
        inner.events.push((event.user_id.to_owned(), record));
        Ok(())
    }

    async fn list_thread_events(
        &self,
        user_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<ThreadEventRecord>, UserCenterError> {
        let inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let mut events: Vec<ThreadEventRecord> = inner
            .events
            .iter()
            .filter(|(owner, event)| owner == user_id && event.id > after)
            .map(|(_, event)| event.clone())
            .collect();
        events.sort_by_key(|event| event.id);
        events.truncate(limit);
        Ok(events)
    }

    async fn set_avatar_path(
        &self,
        user_id: &str,
        relative_path: &str,
    ) -> Result<(), UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        inner
            .avatars
            .insert(user_id.to_owned(), relative_path.to_owned());
        Ok(())
    }

    async fn avatar_path(&self, user_id: &str) -> Result<Option<String>, UserCenterError> {
        let inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        Ok(inner.avatars.get(user_id).cloned())
    }

    async fn list_push_devices(
        &self,
        user_id: &str,
    ) -> Result<Vec<PushDeviceRecord>, UserCenterError> {
        let inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let mut devices: Vec<PushDeviceRecord> = inner
            .push_devices
            .iter()
            .filter(|(owner, _, _, _)| owner == user_id)
            .map(|(_, _, _, record)| record.clone())
            .collect();
        // 与 Postgres 的 `order by created_at desc, id` 一致（id 相同时升序）。
        devices.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(devices)
    }

    async fn upsert_push_device(
        &self,
        user_id: &str,
        device: NewPushDevice,
    ) -> Result<(PushDeviceRecord, bool), UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        if let Some((_, _, sealed, record)) = inner
            .push_devices
            .iter_mut()
            .find(|(owner, sha, _, _)| owner == user_id && *sha == device.token_sha256)
        {
            *sealed = device.token_sealed;
            record.fingerprint = device.fingerprint;
            record.platform = device.platform;
            record.device_name = device.device_name;
            record.app_version = device.app_version;
            record.updated_at = now_rfc3339();
            return Ok((record.clone(), false));
        }
        let now = now_rfc3339();
        let record = PushDeviceRecord {
            id: new_id(),
            fingerprint: device.fingerprint,
            platform: device.platform,
            device_name: device.device_name,
            app_version: device.app_version,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.push_devices.push((
            user_id.to_owned(),
            device.token_sha256,
            device.token_sealed,
            record.clone(),
        ));
        Ok((record, true))
    }

    async fn delete_push_device(
        &self,
        user_id: &str,
        device_id: &str,
    ) -> Result<bool, UserCenterError> {
        let mut inner = self.inner.lock().expect("用户中心存储锁未被毒化");
        let before = inner.push_devices.len();
        inner
            .push_devices
            .retain(|(owner, _, _, record)| !(owner == user_id && record.id == device_id));
        Ok(inner.push_devices.len() != before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_center::ThreadEventKind;

    fn holding(symbol: &str) -> NewHolding {
        NewHolding {
            symbol: symbol.to_owned(),
            shares: 10.0,
            cost_basis: 150.0,
            currency: "USD".to_owned(),
        }
    }

    #[tokio::test]
    async fn memory_holdings_reject_duplicate_symbol() {
        let store = MemoryUserCenterStore::new();
        store
            .create_holding("u1", holding("AAPL"))
            .await
            .expect("建仓");
        let duplicate = store.create_holding("u1", holding("AAPL")).await;
        assert!(matches!(
            duplicate,
            Err(UserCenterError::HoldingExists { .. })
        ));
        // 不同用户可以有同名 symbol。
        store
            .create_holding("u2", holding("AAPL"))
            .await
            .expect("u2 建仓");
        assert_eq!(store.list_holdings("u1").await.expect("列持仓").len(), 1);
    }

    #[tokio::test]
    async fn memory_watchlist_add_is_idempotent_and_keeps_note() {
        let store = MemoryUserCenterStore::new();
        let list = store
            .create_watchlist("u1", "关注", 0)
            .await
            .expect("建自选");
        let (first, created) = store
            .add_watchlist_item("u1", &list.id, "AAPL", Some("长期"), None)
            .await
            .expect("加条目");
        assert!(created);
        let (second, created) = store
            .add_watchlist_item("u1", &list.id, "AAPL", Some("覆盖"), Some(9))
            .await
            .expect("重复加条目");
        assert!(!created, "重复添加必须是幂等的");
        assert_eq!(first, second, "重复添加不覆盖已有条目");
        assert_eq!(second.note.as_deref(), Some("长期"));
        assert_eq!(
            store
                .list_watchlist_items("u1", &list.id)
                .await
                .expect("列条目")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn memory_watchlist_items_sort_by_position() {
        let store = MemoryUserCenterStore::new();
        let list = store
            .create_watchlist("u1", "关注", 0)
            .await
            .expect("建自选");
        for symbol in ["AAA", "BBB", "CCC"] {
            store
                .add_watchlist_item("u1", &list.id, symbol, None, None)
                .await
                .expect("加条目");
        }
        let items = store
            .list_watchlist_items("u1", &list.id)
            .await
            .expect("列条目");
        let moved_id = items.last().expect("至少三条").id.clone();
        store
            .update_watchlist_item("u1", &list.id, &moved_id, None, Some(-1))
            .await
            .expect("改排序");
        let items = store
            .list_watchlist_items("u1", &list.id)
            .await
            .expect("再列条目");
        assert_eq!(items[0].id, moved_id, "position 最小的排最前");
    }

    #[tokio::test]
    async fn memory_watchlists_are_per_user() {
        let store = MemoryUserCenterStore::new();
        let list = store
            .create_watchlist("u1", "关注", 0)
            .await
            .expect("建自选");
        assert!(matches!(
            store.list_watchlist_items("u2", &list.id).await,
            Err(UserCenterError::WatchlistNotFound)
        ));
        assert!(matches!(
            store
                .add_watchlist_item("u2", &list.id, "AAPL", None, None)
                .await,
            Err(UserCenterError::WatchlistNotFound)
        ));
        assert!(matches!(
            store
                .update_watchlist("u2", &list.id, Some("x"), None)
                .await,
            Err(UserCenterError::WatchlistNotFound)
        ));
    }

    #[tokio::test]
    async fn memory_thread_events_page_and_isolate() {
        let store = MemoryUserCenterStore::new();
        for (user, thread) in [("u1", "t1"), ("u1", "t2"), ("u2", "t3")] {
            store
                .record_thread_event(NewThreadEvent {
                    user_id: user,
                    thread_id: thread,
                    kind: ThreadEventKind::ThreadCreated,
                    payload: serde_json::json!({ "thread_id": thread }),
                })
                .await
                .expect("写事件");
        }
        let all = store.list_thread_events("u1", 0, 50).await.expect("列事件");
        assert_eq!(all.len(), 2, "只返回自己的");
        assert!(matches!(all[0].kind, ThreadEventKind::ThreadCreated));
        let page = store
            .list_thread_events("u1", all[0].id, 1)
            .await
            .expect("翻页");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, all[1].id);
    }

    #[tokio::test]
    async fn memory_avatar_path_roundtrip() {
        let store = MemoryUserCenterStore::new();
        assert!(store.avatar_path("u1").await.expect("读头像").is_none());
        store
            .set_avatar_path("u1", "avatars/u1.png")
            .await
            .expect("写头像");
        assert_eq!(
            store.avatar_path("u1").await.expect("再读").as_deref(),
            Some("avatars/u1.png")
        );
    }

    #[tokio::test]
    async fn memory_holding_update_and_delete_are_user_scoped() {
        let store = MemoryUserCenterStore::new();
        let created = store
            .create_holding("u1", holding("AAPL"))
            .await
            .expect("建仓");
        assert!(matches!(
            store
                .update_holding("u2", &created.id, HoldingPatch::default())
                .await,
            Err(UserCenterError::HoldingNotFound)
        ));
        assert!(
            !store
                .delete_holding("u2", &created.id)
                .await
                .expect("删别人的")
        );
        let updated = store
            .update_holding(
                "u1",
                &created.id,
                HoldingPatch {
                    shares: Some(20.0),
                    ..HoldingPatch::default()
                },
            )
            .await
            .expect("改仓");
        assert!((updated.shares - 20.0).abs() < f64::EPSILON);
        assert!((updated.cost_basis - created.cost_basis).abs() < f64::EPSILON);
        assert!(store.delete_holding("u1", &created.id).await.expect("删仓"));
    }
}

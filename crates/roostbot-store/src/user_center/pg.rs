//! 用户中心（进阶）存储的 Postgres 实现。
//!
//! 错误翻译集中在这里：唯一冲突（23505）→ [`UserCenterError::HoldingExists`]，
//! `fetch_optional` 拿到 `None` → 对应的 `NotFound`。API 层只挑状态码，
//! 不再解析数据库错误码（AGENTS.md 第 5 条）。

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_db::{
    AvatarRepo, HoldingRepo, HoldingRow, PushDeviceRepo, PushDeviceRow, PushDeviceUpsertRow,
    ThreadEventRepo, ThreadEventRow, WatchlistItemRow, WatchlistRepo, WatchlistRow,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    HoldingPatch, HoldingRecord, NewHolding, NewPushDevice, NewThreadEvent, PushDeviceRecord,
    ThreadEventKind, ThreadEventRecord, UserCenterError, UserCenterStore, WatchlistItemRecord,
    WatchlistRecord,
};

#[derive(Debug, Clone)]
pub struct PgUserCenterStore {
    pool: PgPool,
}

impl PgUserCenterStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn fmt_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 唯一冲突 = 这个用户的持仓里已经有同一个 symbol。
fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn unavailable(err: &sqlx::Error) -> UserCenterError {
    UserCenterError::Unavailable(err.to_string())
}

fn holding_record(row: HoldingRow) -> HoldingRecord {
    HoldingRecord {
        id: row.id.to_string(),
        symbol: row.symbol,
        shares: row.shares,
        cost_basis: row.cost_basis,
        currency: row.currency,
        created_at: fmt_time(row.created_at),
        updated_at: fmt_time(row.updated_at),
    }
}

fn watchlist_record(row: WatchlistRow) -> WatchlistRecord {
    WatchlistRecord {
        id: row.id.to_string(),
        name: row.name,
        position: row.position,
        created_at: fmt_time(row.created_at),
    }
}

fn item_record(row: WatchlistItemRow) -> WatchlistItemRecord {
    WatchlistItemRecord {
        id: row.id.to_string(),
        watchlist_id: row.watchlist_id.to_string(),
        symbol: row.symbol,
        position: row.position,
        note: row.note,
        created_at: fmt_time(row.created_at),
    }
}

fn event_record(row: ThreadEventRow) -> ThreadEventRecord {
    ThreadEventRecord {
        id: row.id,
        thread_id: row.thread_id.to_string(),
        kind: ThreadEventKind::parse(&row.kind).unwrap_or(ThreadEventKind::ThreadCreated),
        payload: row.payload,
        created_at: fmt_time(row.created_at),
    }
}

fn push_device_record(row: PushDeviceRow) -> PushDeviceRecord {
    PushDeviceRecord {
        id: row.id.to_string(),
        fingerprint: row.fingerprint,
        platform: row.platform,
        device_name: row.device_name,
        app_version: row.app_version,
        created_at: fmt_time(row.created_at),
        updated_at: fmt_time(row.updated_at),
    }
}

fn upserted_push_device(row: PushDeviceUpsertRow) -> (PushDeviceRecord, bool) {
    let created = row.inserted;
    let record = PushDeviceRecord {
        id: row.id.to_string(),
        fingerprint: row.fingerprint,
        platform: row.platform,
        device_name: row.device_name,
        app_version: row.app_version,
        created_at: fmt_time(row.created_at),
        updated_at: fmt_time(row.updated_at),
    };
    (record, created)
}

#[async_trait]
impl UserCenterStore for PgUserCenterStore {
    async fn list_holdings(&self, user_id: &str) -> Result<Vec<HoldingRecord>, UserCenterError> {
        HoldingRepo::list(&self.pool, user_id)
            .await
            .map(|rows| rows.into_iter().map(holding_record).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn create_holding(
        &self,
        user_id: &str,
        new: NewHolding,
    ) -> Result<HoldingRecord, UserCenterError> {
        let id = Uuid::now_v7();
        HoldingRepo::create(
            &self.pool,
            id,
            user_id,
            &new.symbol,
            new.shares,
            new.cost_basis,
            &new.currency,
        )
        .await
        .map(holding_record)
        .map_err(|err| {
            if is_unique_violation(&err) {
                UserCenterError::HoldingExists { symbol: new.symbol }
            } else {
                unavailable(&err)
            }
        })
    }

    async fn update_holding(
        &self,
        user_id: &str,
        holding_id: &str,
        patch: HoldingPatch,
    ) -> Result<HoldingRecord, UserCenterError> {
        let id = Uuid::parse_str(holding_id).map_err(|_| UserCenterError::HoldingNotFound)?;
        HoldingRepo::update(
            &self.pool,
            user_id,
            id,
            patch.symbol.as_deref(),
            patch.shares,
            patch.cost_basis,
            patch.currency.as_deref(),
        )
        .await
        .map_err(|err| {
            if is_unique_violation(&err) {
                UserCenterError::HoldingExists {
                    symbol: patch.symbol.clone().unwrap_or_default(),
                }
            } else {
                unavailable(&err)
            }
        })?
        .map(holding_record)
        .ok_or(UserCenterError::HoldingNotFound)
    }

    async fn delete_holding(
        &self,
        user_id: &str,
        holding_id: &str,
    ) -> Result<bool, UserCenterError> {
        let id = Uuid::parse_str(holding_id).map_err(|_| UserCenterError::HoldingNotFound)?;
        HoldingRepo::delete(&self.pool, user_id, id)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn list_watchlists(
        &self,
        user_id: &str,
    ) -> Result<Vec<WatchlistRecord>, UserCenterError> {
        WatchlistRepo::list(&self.pool, user_id)
            .await
            .map(|rows| rows.into_iter().map(watchlist_record).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn create_watchlist(
        &self,
        user_id: &str,
        name: &str,
        position: i32,
    ) -> Result<WatchlistRecord, UserCenterError> {
        WatchlistRepo::create(&self.pool, Uuid::now_v7(), user_id, name, position)
            .await
            .map(watchlist_record)
            .map_err(|err| unavailable(&err))
    }

    async fn update_watchlist(
        &self,
        user_id: &str,
        watchlist_id: &str,
        name: Option<&str>,
        position: Option<i32>,
    ) -> Result<WatchlistRecord, UserCenterError> {
        let id = Uuid::parse_str(watchlist_id).map_err(|_| UserCenterError::WatchlistNotFound)?;
        WatchlistRepo::update(&self.pool, user_id, id, name, position)
            .await
            .map_err(|err| unavailable(&err))?
            .map(watchlist_record)
            .ok_or(UserCenterError::WatchlistNotFound)
    }

    async fn delete_watchlist(
        &self,
        user_id: &str,
        watchlist_id: &str,
    ) -> Result<bool, UserCenterError> {
        let id = Uuid::parse_str(watchlist_id).map_err(|_| UserCenterError::WatchlistNotFound)?;
        WatchlistRepo::delete(&self.pool, user_id, id)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn list_watchlist_items(
        &self,
        user_id: &str,
        watchlist_id: &str,
    ) -> Result<Vec<WatchlistItemRecord>, UserCenterError> {
        let id = Uuid::parse_str(watchlist_id).map_err(|_| UserCenterError::WatchlistNotFound)?;
        // 越权与不存在同形：先问归属，再读条目。
        if !WatchlistRepo::owned(&self.pool, user_id, id)
            .await
            .map_err(|err| unavailable(&err))?
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        WatchlistRepo::list_items(&self.pool, id)
            .await
            .map(|rows| rows.into_iter().map(item_record).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn add_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        symbol: &str,
        note: Option<&str>,
        position: Option<i32>,
    ) -> Result<(WatchlistItemRecord, bool), UserCenterError> {
        let id = Uuid::parse_str(watchlist_id).map_err(|_| UserCenterError::WatchlistNotFound)?;
        if !WatchlistRepo::owned(&self.pool, user_id, id)
            .await
            .map_err(|err| unavailable(&err))?
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        // 没给 position 就追加到末尾（count 与列表顺序一致，不放进唯一约束）。
        let position = if let Some(position) = position {
            position
        } else {
            let existing = WatchlistRepo::list_items(&self.pool, id)
                .await
                .map_err(|err| unavailable(&err))?;
            i32::try_from(existing.len()).unwrap_or(i32::MAX)
        };
        if let Some(row) =
            WatchlistRepo::insert_item(&self.pool, Uuid::now_v7(), id, symbol, position, note)
                .await
                .map_err(|err| unavailable(&err))?
        {
            return Ok((item_record(row), true));
        }
        // 冲突：这一条已经在列表里了 —— 原样返回，语义是幂等 200。
        WatchlistRepo::find_item(&self.pool, id, symbol)
            .await
            .map_err(|err| unavailable(&err))?
            .map(|row| (item_record(row), false))
            .ok_or(UserCenterError::ItemNotFound)
    }

    async fn update_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        item_id: &str,
        note: Option<Option<String>>,
        position: Option<i32>,
    ) -> Result<WatchlistItemRecord, UserCenterError> {
        let watchlist =
            Uuid::parse_str(watchlist_id).map_err(|_| UserCenterError::WatchlistNotFound)?;
        let item = Uuid::parse_str(item_id).map_err(|_| UserCenterError::ItemNotFound)?;
        if !WatchlistRepo::owned(&self.pool, user_id, watchlist)
            .await
            .map_err(|err| unavailable(&err))?
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        WatchlistRepo::update_item(
            &self.pool,
            watchlist,
            item,
            note.as_ref().map(Option::as_deref),
            position,
        )
        .await
        .map_err(|err| unavailable(&err))?
        .map(item_record)
        .ok_or(UserCenterError::ItemNotFound)
    }

    async fn delete_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        item_id: &str,
    ) -> Result<bool, UserCenterError> {
        let watchlist =
            Uuid::parse_str(watchlist_id).map_err(|_| UserCenterError::WatchlistNotFound)?;
        let item = Uuid::parse_str(item_id).map_err(|_| UserCenterError::ItemNotFound)?;
        if !WatchlistRepo::owned(&self.pool, user_id, watchlist)
            .await
            .map_err(|err| unavailable(&err))?
        {
            return Err(UserCenterError::WatchlistNotFound);
        }
        WatchlistRepo::delete_item(&self.pool, watchlist, item)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn record_thread_event(&self, event: NewThreadEvent<'_>) -> Result<(), UserCenterError> {
        let thread_id = Uuid::parse_str(event.thread_id)
            .map_err(|_| UserCenterError::Unavailable("线程 id 不是合法 UUID".to_owned()))?;
        ThreadEventRepo::insert(
            &self.pool,
            event.user_id,
            thread_id,
            event.kind.as_str(),
            &event.payload,
        )
        .await
        .map(|_| ())
        .map_err(|err| unavailable(&err))
    }

    async fn list_thread_events(
        &self,
        user_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<ThreadEventRecord>, UserCenterError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        ThreadEventRepo::list(&self.pool, user_id, after, limit)
            .await
            .map(|rows| rows.into_iter().map(event_record).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn set_avatar_path(
        &self,
        user_id: &str,
        relative_path: &str,
    ) -> Result<(), UserCenterError> {
        AvatarRepo::set_path(&self.pool, user_id, relative_path)
            .await
            .map_err(|err| unavailable(&err))?
            .then_some(())
            .ok_or_else(|| UserCenterError::Unavailable("用户不存在".to_owned()))
    }

    async fn avatar_path(&self, user_id: &str) -> Result<Option<String>, UserCenterError> {
        AvatarRepo::path(&self.pool, user_id)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn list_push_devices(
        &self,
        user_id: &str,
    ) -> Result<Vec<PushDeviceRecord>, UserCenterError> {
        PushDeviceRepo::list(&self.pool, user_id)
            .await
            .map(|rows| rows.into_iter().map(push_device_record).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn upsert_push_device(
        &self,
        user_id: &str,
        device: NewPushDevice,
    ) -> Result<(PushDeviceRecord, bool), UserCenterError> {
        PushDeviceRepo::upsert(
            &self.pool,
            Uuid::now_v7(),
            user_id,
            &device.token_sha256,
            &device.token_sealed,
            &device.fingerprint,
            &device.platform,
            &device.device_name,
            &device.app_version,
        )
        .await
        .map(upserted_push_device)
        .map_err(|err| unavailable(&err))
    }

    async fn delete_push_device(
        &self,
        user_id: &str,
        device_id: &str,
    ) -> Result<bool, UserCenterError> {
        // 非 UUID / 别人的 id 都按"不存在"处理（404），不泄露存在性。
        let Ok(id) = Uuid::parse_str(device_id) else {
            return Ok(false);
        };
        PushDeviceRepo::delete(&self.pool, user_id, id)
            .await
            .map_err(|err| unavailable(&err))
    }
}

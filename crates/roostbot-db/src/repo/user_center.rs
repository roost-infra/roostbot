//! 用户中心（进阶）仓储：持仓、自选股、线程事件流、头像路径。
//!
//! 并发原语：
//! - `portfolio_holdings` 的 `unique (user_id, symbol)`：重复创建由索引拒绝，
//!   应用层翻译成 409 `holding_exists`；
//! - `watchlist_items` 的 `unique (watchlist_id, symbol)`：重复添加由
//!   `on conflict do nothing` 折叠，再读回已存在的那一行 —— 语义是**幂等**；
//! - `thread_events.id` 是 bigserial：用户级变更流按自增 id 分页（`?after=`），
//!   `(user_id, id)` 索引保证"只读自己的"是索引扫描而不是全表扫后过滤。
//!
//! 归属校验（越权 → 404，不区分"不存在"与"不是你的"）一律写进 SQL 的
//! `exists (select 1 from watchlists where id = $n and user_id = $m)`，
//! 不靠调用方先查后判 —— 否则两个请求之间会有 TOCTOU 窗口。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct HoldingRow {
    pub id: Uuid,
    pub symbol: String,
    pub shares: f64,
    pub cost_basis: f64,
    pub currency: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct WatchlistRow {
    pub id: Uuid,
    pub name: String,
    pub position: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct WatchlistItemRow {
    pub id: Uuid,
    pub watchlist_id: Uuid,
    pub symbol: String,
    pub position: i32,
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct ThreadEventRow {
    pub id: i64,
    pub thread_id: Uuid,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

/// 持仓。**没有市价列**：估值属于行情（批次 8a），不属于用户数据。
#[derive(Debug, Clone, Default)]
pub struct HoldingRepo;

impl HoldingRepo {
    pub async fn list(pool: &PgPool, user_id: &str) -> Result<Vec<HoldingRow>, sqlx::Error> {
        sqlx::query_as::<_, HoldingRow>(
            "select id, symbol, shares, cost_basis, currency, created_at, updated_at \
             from portfolio_holdings where user_id = $1 order by created_at, id",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// 撞 `unique (user_id, symbol)` 时返回 23505，由 store 翻译成"已存在"。
    pub async fn create(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        symbol: &str,
        shares: f64,
        cost_basis: f64,
        currency: &str,
    ) -> Result<HoldingRow, sqlx::Error> {
        sqlx::query_as::<_, HoldingRow>(
            "insert into portfolio_holdings (id, user_id, symbol, shares, cost_basis, currency) \
             values ($1, $2, $3, $4, $5, $6) \
             returning id, symbol, shares, cost_basis, currency, created_at, updated_at",
        )
        .bind(id)
        .bind(user_id)
        .bind(symbol)
        .bind(shares)
        .bind(cost_basis)
        .bind(currency)
        .fetch_one(pool)
        .await
    }

    /// 部分更新：`None` = 该字段不动。改 symbol 撞唯一索引同样返回 23505。
    pub async fn update(
        pool: &PgPool,
        user_id: &str,
        id: Uuid,
        symbol: Option<&str>,
        shares: Option<f64>,
        cost_basis: Option<f64>,
        currency: Option<&str>,
    ) -> Result<Option<HoldingRow>, sqlx::Error> {
        sqlx::query_as::<_, HoldingRow>(
            "update portfolio_holdings set \
                 symbol = coalesce($3, symbol), \
                 shares = coalesce($4, shares), \
                 cost_basis = coalesce($5, cost_basis), \
                 currency = coalesce($6, currency), \
                 updated_at = now() \
             where id = $1 and user_id = $2 \
             returning id, symbol, shares, cost_basis, currency, created_at, updated_at",
        )
        .bind(id)
        .bind(user_id)
        .bind(symbol)
        .bind(shares)
        .bind(cost_basis)
        .bind(currency)
        .fetch_optional(pool)
        .await
    }

    /// `true` = 真删掉了一行（别人的行删不到，返回 `false`）。
    pub async fn delete(pool: &PgPool, user_id: &str, id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query("delete from portfolio_holdings where id = $1 and user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct WatchlistRepo;

impl WatchlistRepo {
    /// 该 watchlist 是否属于这个用户。越权的读写一律先问这一句。
    pub async fn owned(
        pool: &PgPool,
        user_id: &str,
        watchlist_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar::<_, bool>(
            "select exists (select 1 from watchlists where id = $1 and user_id = $2)",
        )
        .bind(watchlist_id)
        .bind(user_id)
        .fetch_one(pool)
        .await
    }

    pub async fn list(pool: &PgPool, user_id: &str) -> Result<Vec<WatchlistRow>, sqlx::Error> {
        sqlx::query_as::<_, WatchlistRow>(
            "select id, name, position, created_at from watchlists \
             where user_id = $1 order by position, created_at, id",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    pub async fn create(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        name: &str,
        position: i32,
    ) -> Result<WatchlistRow, sqlx::Error> {
        sqlx::query_as::<_, WatchlistRow>(
            "insert into watchlists (id, user_id, name, position) values ($1, $2, $3, $4) \
             returning id, name, position, created_at",
        )
        .bind(id)
        .bind(user_id)
        .bind(name)
        .bind(position)
        .fetch_one(pool)
        .await
    }

    pub async fn update(
        pool: &PgPool,
        user_id: &str,
        watchlist_id: Uuid,
        name: Option<&str>,
        position: Option<i32>,
    ) -> Result<Option<WatchlistRow>, sqlx::Error> {
        sqlx::query_as::<_, WatchlistRow>(
            "update watchlists set name = coalesce($3, name), \
                 position = coalesce($4, position) \
             where id = $1 and user_id = $2 \
             returning id, name, position, created_at",
        )
        .bind(watchlist_id)
        .bind(user_id)
        .bind(name)
        .bind(position)
        .fetch_optional(pool)
        .await
    }

    pub async fn delete(
        pool: &PgPool,
        user_id: &str,
        watchlist_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query("delete from watchlists where id = $1 and user_id = $2")
            .bind(watchlist_id)
            .bind(user_id)
            .execute(pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    pub async fn list_items(
        pool: &PgPool,
        watchlist_id: Uuid,
    ) -> Result<Vec<WatchlistItemRow>, sqlx::Error> {
        sqlx::query_as::<_, WatchlistItemRow>(
            "select id, watchlist_id, symbol, position, note, created_at from watchlist_items \
             where watchlist_id = $1 order by position, created_at, id",
        )
        .bind(watchlist_id)
        .fetch_all(pool)
        .await
    }

    pub async fn find_item(
        pool: &PgPool,
        watchlist_id: Uuid,
        symbol: &str,
    ) -> Result<Option<WatchlistItemRow>, sqlx::Error> {
        sqlx::query_as::<_, WatchlistItemRow>(
            "select id, watchlist_id, symbol, position, note, created_at from watchlist_items \
             where watchlist_id = $1 and symbol = $2",
        )
        .bind(watchlist_id)
        .bind(symbol)
        .fetch_optional(pool)
        .await
    }

    /// **幂等插入**：冲突时不留副作用（不改 note / position），由调用方再读回原行。
    pub async fn insert_item(
        pool: &PgPool,
        id: Uuid,
        watchlist_id: Uuid,
        symbol: &str,
        position: i32,
        note: Option<&str>,
    ) -> Result<Option<WatchlistItemRow>, sqlx::Error> {
        sqlx::query_as::<_, WatchlistItemRow>(
            "insert into watchlist_items (id, watchlist_id, symbol, position, note) \
             values ($1, $2, $3, $4, $5) \
             on conflict (watchlist_id, symbol) do nothing \
             returning id, watchlist_id, symbol, position, note, created_at",
        )
        .bind(id)
        .bind(watchlist_id)
        .bind(symbol)
        .bind(position)
        .bind(note)
        .fetch_optional(pool)
        .await
    }

    pub async fn update_item(
        pool: &PgPool,
        watchlist_id: Uuid,
        item_id: Uuid,
        // `None` = 不动；`Some(None)` = 清空；`Some(Some(note))` = 写入。
        note: Option<Option<&str>>,
        position: Option<i32>,
    ) -> Result<Option<WatchlistItemRow>, sqlx::Error> {
        let note_given = note.is_some();
        let note_value = note.flatten();
        sqlx::query_as::<_, WatchlistItemRow>(
            "update watchlist_items set \
                 note = case when $3 then $4 else note end, \
                 position = coalesce($5, position) \
             where id = $1 and watchlist_id = $2 \
             returning id, watchlist_id, symbol, position, note, created_at",
        )
        .bind(item_id)
        .bind(watchlist_id)
        .bind(note_given)
        .bind(note_value)
        .bind(position)
        .fetch_optional(pool)
        .await
    }

    pub async fn delete_item(
        pool: &PgPool,
        watchlist_id: Uuid,
        item_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let affected =
            sqlx::query("delete from watchlist_items where id = $1 and watchlist_id = $2")
                .bind(item_id)
                .bind(watchlist_id)
                .execute(pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }
}

/// 用户级变更流。**写入是尽力而为**（调用方只记日志）：这是feed，不是真相。
#[derive(Debug, Clone, Default)]
pub struct ThreadEventRepo;

impl ThreadEventRepo {
    pub async fn insert(
        pool: &PgPool,
        user_id: &str,
        thread_id: Uuid,
        kind: &str,
        payload: &serde_json::Value,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar::<_, i64>(
            "insert into thread_events (user_id, thread_id, kind, payload) \
             values ($1, $2, $3, $4) returning id",
        )
        .bind(user_id)
        .bind(thread_id)
        .bind(kind)
        .bind(payload)
        .fetch_one(pool)
        .await
    }

    /// 只返回 `user_id` 自己的、`id > after` 的事件，按 id 升序。
    pub async fn list(
        pool: &PgPool,
        user_id: &str,
        after: i64,
        limit: i64,
    ) -> Result<Vec<ThreadEventRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadEventRow>(
            "select id, thread_id, kind, payload, created_at from thread_events \
             where user_id = $1 and id > $2 order by id limit $3",
        )
        .bind(user_id)
        .bind(after)
        .bind(limit)
        .fetch_all(pool)
        .await
    }
}

/// 头像路径。**只存相对 `data_dir` 的路径**，宿主机目录永不入库。
#[derive(Debug, Clone, Default)]
pub struct AvatarRepo;

impl AvatarRepo {
    pub async fn set_path(
        pool: &PgPool,
        user_id: &str,
        avatar_path: &str,
    ) -> Result<bool, sqlx::Error> {
        let affected =
            sqlx::query("update users set avatar_path = $2, updated_at = now() where id = $1")
                .bind(user_id)
                .bind(avatar_path)
                .execute(pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }

    pub async fn path(pool: &PgPool, user_id: &str) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar::<_, Option<String>>("select avatar_path from users where id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map(Option::flatten)
    }
}

// ---------------------------------------------------------------- 推送设备

/// 一个推送设备行（**不含** token 明文 / 密文）。
#[derive(Debug, Clone, FromRow)]
pub struct PushDeviceRow {
    pub id: Uuid,
    pub fingerprint: String,
    pub platform: String,
    pub device_name: String,
    pub app_version: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// upsert 的结果：行 + 这次是否真的插入了新行。
#[derive(Debug, Clone, FromRow)]
pub struct PushDeviceUpsertRow {
    pub id: Uuid,
    pub fingerprint: String,
    pub platform: String,
    pub device_name: String,
    pub app_version: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// `true` = insert；`false` = 撞唯一索引后走了 update。
    pub inserted: bool,
}

/// 推送设备（issue #325）。
///
/// 并发不变量：`unique (user_id, token_sha256)` 把"同一用户同一 token"折叠成一行；
/// upsert 用数据库的 `on conflict do update` 完成，不在应用层先查后写。
#[derive(Debug, Clone, Default)]
pub struct PushDeviceRepo;

impl PushDeviceRepo {
    pub async fn list(pool: &PgPool, user_id: &str) -> Result<Vec<PushDeviceRow>, sqlx::Error> {
        sqlx::query_as::<_, PushDeviceRow>(
            "select id, fingerprint, platform, device_name, app_version, created_at, updated_at \
             from push_devices where user_id = $1 order by created_at desc, id",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// 幂等注册。`xmax = 0` 是 PostgreSQL 的"这一行来自 insert 而不是 update"
    /// 判据；它只影响返回状态码（201 / 200），不影响唯一性。
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        token_sha256: &str,
        token_sealed: &[u8],
        fingerprint: &str,
        platform: &str,
        device_name: &str,
        app_version: &str,
    ) -> Result<PushDeviceUpsertRow, sqlx::Error> {
        sqlx::query_as::<_, PushDeviceUpsertRow>(
            "insert into push_devices \
                 (id, user_id, token_sha256, token_sealed, fingerprint, platform, device_name, app_version) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             on conflict (user_id, token_sha256) do update set \
                 token_sealed = excluded.token_sealed, \
                 fingerprint = excluded.fingerprint, \
                 platform = excluded.platform, \
                 device_name = excluded.device_name, \
                 app_version = excluded.app_version, \
                 updated_at = now() \
             returning id, fingerprint, platform, device_name, app_version, created_at, updated_at, \
                 (xmax = 0) as inserted",
        )
        .bind(id)
        .bind(user_id)
        .bind(token_sha256)
        .bind(token_sealed)
        .bind(fingerprint)
        .bind(platform)
        .bind(device_name)
        .bind(app_version)
        .fetch_one(pool)
        .await
    }

    /// `true` = 真删掉了一行。别人的 / 不存在的 id 都删不到。
    pub async fn delete(pool: &PgPool, user_id: &str, id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query("delete from push_devices where id = $1 and user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }
}

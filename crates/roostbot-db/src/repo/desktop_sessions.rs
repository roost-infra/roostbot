//! 桌面会话仓储（迁移 `0041_desktop_sessions.sql`）。
//!
//! 时间列与其它仓储一致，由 SQL 产出 RFC 3339（UTC，毫秒）字符串；写入时把
//! RFC 3339 字符串按 `timestamptz` 绑定，控制面与内存实现共用同一个时钟形状。
//!
//! 并发不变量：
//! - `desktop_sessions_one_control` 是部分唯一索引：每台机器至多一条活跃 control，
//!   重复插入由 23505 裁决（store 层翻成 `StoreError::Conflict`）；
//! - `end` 带 `ended_at is null`，重复释放幂等（返回当前行，不改 `end_reason`）；
//! - 列表按 `(computer_id, started_at desc)` 走索引。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 库里的一条桌面会话。
#[derive(Debug, Clone, FromRow)]
pub struct DesktopSessionRow {
    pub session_id: Uuid,
    pub computer_id: Uuid,
    pub user_id: String,
    pub role: String,
    pub started_at: String,
    pub last_activity_at: String,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
    pub ticket_hash: String,
    pub ticket_expires_at: String,
}

/// 新建一条会话的绑定值（时间由控制面生成，便于测试与多副本对齐）。
#[derive(Debug, Clone)]
pub struct NewDesktopSessionRow<'a> {
    pub session_id: Uuid,
    pub computer_id: Uuid,
    pub user_id: &'a str,
    pub role: &'a str,
    pub started_at: &'a str,
    pub last_activity_at: &'a str,
    pub ticket_hash: &'a str,
    pub ticket_expires_at: &'a str,
}

const COLUMNS: &str = "session_id, computer_id, user_id, role, \
     to_char(started_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as started_at, \
     to_char(last_activity_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as last_activity_at, \
     to_char(ended_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as ended_at, \
     end_reason, ticket_hash, \
     to_char(ticket_expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as ticket_expires_at";

#[derive(Debug, Clone, Default)]
pub struct DesktopSessionRepo;

impl DesktopSessionRepo {
    /// 插入一条会话。活跃 control 重复时返回 23505。
    pub async fn create(
        pool: &PgPool,
        new: &NewDesktopSessionRow<'_>,
    ) -> Result<DesktopSessionRow, sqlx::Error> {
        sqlx::query_as::<_, DesktopSessionRow>(&format!(
            "insert into desktop_sessions \
               (session_id, computer_id, user_id, role, started_at, last_activity_at, \
                ticket_hash, ticket_expires_at) \
             values ($1, $2, $3, $4, $5::timestamptz, $6::timestamptz, $7, $8::timestamptz) \
             returning {COLUMNS}"
        ))
        .bind(new.session_id)
        .bind(new.computer_id)
        .bind(new.user_id)
        .bind(new.role)
        .bind(new.started_at)
        .bind(new.last_activity_at)
        .bind(new.ticket_hash)
        .bind(new.ticket_expires_at)
        .fetch_one(pool)
        .await
    }

    /// 最近 `limit` 条（含已结束），`started_at` 倒序。
    pub async fn recent(
        pool: &PgPool,
        computer_id: Uuid,
        limit: i64,
    ) -> Result<Vec<DesktopSessionRow>, sqlx::Error> {
        sqlx::query_as::<_, DesktopSessionRow>(&format!(
            "select {COLUMNS} from desktop_sessions \
             where computer_id = $1 \
             order by started_at desc, session_id desc \
             limit $2"
        ))
        .bind(computer_id)
        .bind(limit)
        .fetch_all(pool)
        .await
    }

    /// 该机器还没结束的会话（view 可以多条，control 至多一条）。
    pub async fn active(
        pool: &PgPool,
        computer_id: Uuid,
    ) -> Result<Vec<DesktopSessionRow>, sqlx::Error> {
        sqlx::query_as::<_, DesktopSessionRow>(&format!(
            "select {COLUMNS} from desktop_sessions \
             where computer_id = $1 and ended_at is null \
             order by started_at asc, session_id asc"
        ))
        .bind(computer_id)
        .fetch_all(pool)
        .await
    }

    /// 结束一条会话；已结束的不覆盖（`ended_at is null`）。
    ///
    /// 返回结束后的行；行不存在或不属于这台机器时 `None`。
    pub async fn end(
        pool: &PgPool,
        computer_id: Uuid,
        session_id: Uuid,
        reason: &str,
        at: &str,
    ) -> Result<Option<DesktopSessionRow>, sqlx::Error> {
        let ended = sqlx::query_as::<_, DesktopSessionRow>(&format!(
            "update desktop_sessions \
                set ended_at = $4::timestamptz, end_reason = $3 \
              where session_id = $1 and computer_id = $2 and ended_at is null \
              returning {COLUMNS}"
        ))
        .bind(session_id)
        .bind(computer_id)
        .bind(reason)
        .bind(at)
        .fetch_optional(pool)
        .await?;
        if ended.is_some() {
            return Ok(ended);
        }
        // 已经结束 / 不存在：回当前行，让调用方区分 404 与幂等释放。
        sqlx::query_as::<_, DesktopSessionRow>(&format!(
            "select {COLUMNS} from desktop_sessions where session_id = $1 and computer_id = $2"
        ))
        .bind(session_id)
        .bind(computer_id)
        .fetch_optional(pool)
        .await
    }

    /// 结束这台机器上所有活跃 control（接管 / 空置超时）。
    pub async fn end_active_control(
        pool: &PgPool,
        computer_id: Uuid,
        reason: &str,
        at: &str,
    ) -> Result<Vec<DesktopSessionRow>, sqlx::Error> {
        sqlx::query_as::<_, DesktopSessionRow>(&format!(
            "update desktop_sessions \
                set ended_at = $3::timestamptz, end_reason = $2 \
              where computer_id = $1 and role = 'control' and ended_at is null \
              returning {COLUMNS}"
        ))
        .bind(computer_id)
        .bind(reason)
        .bind(at)
        .fetch_all(pool)
        .await
    }

    /// 刷新活跃会话的活动时间。`session_id` 为 `None` 时刷这台机器所有活跃会话。
    pub async fn touch(
        pool: &PgPool,
        computer_id: Uuid,
        session_id: Option<Uuid>,
        at: &str,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "update desktop_sessions set last_activity_at = $3::timestamptz \
              where computer_id = $1 and ended_at is null \
                and ($2::uuid is null or session_id = $2)",
        )
        .bind(computer_id)
        .bind(session_id)
        .bind(at)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }
}

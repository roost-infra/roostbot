//! Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 唯一性、幂等释放、排序都由 SQL / 部分唯一索引保证，这里不重复实现并发规则。

use async_trait::async_trait;
use roostbot_core::ComputerId;
use roostbot_db::{DesktopSessionRepo, DesktopSessionRow, NewDesktopSessionRow};
use sqlx::PgPool;
use uuid::Uuid;

use super::{DesktopRole, DesktopSession, DesktopSessionStore, NewDesktopSession};
use crate::StoreError;

#[derive(Debug, Clone)]
pub struct PgDesktopSessionStore {
    pool: PgPool,
}

impl PgDesktopSessionStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    // 23505 = 部分唯一索引 `desktop_sessions_one_control` 撞了。
    if let sqlx::Error::Database(database) = err
        && database.code().as_deref() == Some("23505")
    {
        return StoreError::Conflict(
            "desktop_control_busy: 这台机器已经有 control 会话".to_owned(),
        );
    }
    StoreError::Unavailable(err.to_string())
}

fn from_row(row: DesktopSessionRow) -> DesktopSession {
    DesktopSession {
        session_id: row.session_id,
        computer_id: ComputerId::from_uuid(row.computer_id),
        user_id: row.user_id,
        // 迁移的 check 只允许两个值；万一读到意外值，按 control 处理（fail closed：
        // 不能因为解析失败而凭空多出一条"不独占"的 control）。
        role: DesktopRole::parse(&row.role).unwrap_or(DesktopRole::Control),
        started_at: row.started_at,
        last_activity_at: row.last_activity_at,
        ended_at: row.ended_at,
        end_reason: row.end_reason,
        ticket_hash: row.ticket_hash,
        ticket_expires_at: row.ticket_expires_at,
    }
}

#[async_trait]
impl DesktopSessionStore for PgDesktopSessionStore {
    async fn create(&self, new: NewDesktopSession) -> Result<DesktopSession, StoreError> {
        let row = DesktopSessionRepo::create(
            &self.pool,
            &NewDesktopSessionRow {
                session_id: new.session_id,
                computer_id: new.computer_id.as_uuid(),
                user_id: &new.user_id,
                role: new.role.as_str(),
                started_at: &new.started_at,
                last_activity_at: &new.last_activity_at,
                ticket_hash: &new.ticket_hash,
                ticket_expires_at: &new.ticket_expires_at,
            },
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(from_row(row))
    }

    async fn recent(
        &self,
        computer_id: ComputerId,
        limit: usize,
    ) -> Result<Vec<DesktopSession>, StoreError> {
        let rows = DesktopSessionRepo::recent(
            &self.pool,
            computer_id.as_uuid(),
            i64::try_from(limit).unwrap_or(i64::MAX),
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    async fn active(&self, computer_id: ComputerId) -> Result<Vec<DesktopSession>, StoreError> {
        let rows = DesktopSessionRepo::active(&self.pool, computer_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    async fn end(
        &self,
        computer_id: ComputerId,
        session_id: Uuid,
        reason: &str,
        at: &str,
    ) -> Result<Option<DesktopSession>, StoreError> {
        DesktopSessionRepo::end(&self.pool, computer_id.as_uuid(), session_id, reason, at)
            .await
            .map(|row| row.map(from_row))
            .map_err(|err| db_error(&err))
    }

    async fn end_active_control(
        &self,
        computer_id: ComputerId,
        reason: &str,
        at: &str,
    ) -> Result<Vec<DesktopSession>, StoreError> {
        let rows =
            DesktopSessionRepo::end_active_control(&self.pool, computer_id.as_uuid(), reason, at)
                .await
                .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    async fn touch(
        &self,
        computer_id: ComputerId,
        session_id: Option<Uuid>,
        at: &str,
    ) -> Result<(), StoreError> {
        DesktopSessionRepo::touch(&self.pool, computer_id.as_uuid(), session_id, at)
            .await
            .map(|_| ())
            .map_err(|err| db_error(&err))
    }
}

//! 内存实现：契约测试与无数据库开发用。
//!
//! 语义与 Postgres 对齐：
//! - 每台机器同时至多一条活跃 control（冲突 → [`StoreError::Conflict`]）；
//! - `end` 只结束还没结束的行；已结束的重复释放回当前行（幂等）；
//! - `recent` 按 `started_at` 倒序（同一时间戳按 `session_id` 倒序，与 SQL 一致）。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use roostbot_core::ComputerId;
use uuid::Uuid;

use super::{DesktopSession, DesktopSessionStore, NewDesktopSession};
use crate::StoreError;

#[derive(Debug, Default)]
pub struct MemoryDesktopSessionStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    sessions: HashMap<Uuid, DesktopSession>,
}

impl MemoryDesktopSessionStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("桌面会话存储锁未被毒化")
    }

    /// 这台机器上是否有另一条活跃 control。
    fn has_active_control(inner: &Inner, computer_id: ComputerId, exclude: Uuid) -> bool {
        inner.sessions.values().any(|session| {
            session.computer_id == computer_id
                && session.role.is_exclusive()
                && session.is_active()
                && session.session_id != exclude
        })
    }
}

#[async_trait]
impl DesktopSessionStore for MemoryDesktopSessionStore {
    async fn create(&self, new: NewDesktopSession) -> Result<DesktopSession, StoreError> {
        let mut inner = self.lock();
        if new.role.is_exclusive()
            && Self::has_active_control(&inner, new.computer_id, new.session_id)
        {
            return Err(StoreError::Conflict(
                "desktop_control_busy: 这台机器已经有 control 会话".to_owned(),
            ));
        }
        let session = DesktopSession {
            session_id: new.session_id,
            computer_id: new.computer_id,
            user_id: new.user_id,
            role: new.role,
            started_at: new.started_at,
            last_activity_at: new.last_activity_at,
            ended_at: None,
            end_reason: None,
            ticket_hash: new.ticket_hash,
            ticket_expires_at: new.ticket_expires_at,
        };
        inner.sessions.insert(session.session_id, session.clone());
        Ok(session)
    }

    async fn recent(
        &self,
        computer_id: ComputerId,
        limit: usize,
    ) -> Result<Vec<DesktopSession>, StoreError> {
        let inner = self.lock();
        let mut sessions: Vec<DesktopSession> = inner
            .sessions
            .values()
            .filter(|session| session.computer_id == computer_id)
            .cloned()
            .collect();
        sessions.sort_by(|left, right| {
            right
                .started_at
                .cmp(&left.started_at)
                .then_with(|| right.session_id.cmp(&left.session_id))
        });
        sessions.truncate(limit);
        Ok(sessions)
    }

    async fn active(&self, computer_id: ComputerId) -> Result<Vec<DesktopSession>, StoreError> {
        let inner = self.lock();
        let mut sessions: Vec<DesktopSession> = inner
            .sessions
            .values()
            .filter(|session| session.computer_id == computer_id && session.is_active())
            .cloned()
            .collect();
        sessions.sort_by(|left, right| {
            left.started_at
                .cmp(&right.started_at)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        Ok(sessions)
    }

    async fn end(
        &self,
        computer_id: ComputerId,
        session_id: Uuid,
        reason: &str,
        at: &str,
    ) -> Result<Option<DesktopSession>, StoreError> {
        let mut inner = self.lock();
        let Some(session) = inner
            .sessions
            .get_mut(&session_id)
            .filter(|session| session.computer_id == computer_id)
        else {
            return Ok(None);
        };
        // 已结束的不覆盖 end_reason：重复释放是幂等的。
        if session.is_active() {
            session.ended_at = Some(at.to_owned());
            session.end_reason = Some(reason.to_owned());
        }
        Ok(Some(session.clone()))
    }

    async fn end_active_control(
        &self,
        computer_id: ComputerId,
        reason: &str,
        at: &str,
    ) -> Result<Vec<DesktopSession>, StoreError> {
        let mut inner = self.lock();
        let mut ended = Vec::new();
        for session in inner.sessions.values_mut() {
            if session.computer_id == computer_id
                && session.role.is_exclusive()
                && session.is_active()
            {
                session.ended_at = Some(at.to_owned());
                session.end_reason = Some(reason.to_owned());
                ended.push(session.clone());
            }
        }
        Ok(ended)
    }

    async fn touch(
        &self,
        computer_id: ComputerId,
        session_id: Option<Uuid>,
        at: &str,
    ) -> Result<(), StoreError> {
        let mut inner = self.lock();
        for session in inner.sessions.values_mut() {
            if session.computer_id == computer_id
                && session.is_active()
                && session_id.is_none_or(|id| id == session.session_id)
            {
                at.clone_into(&mut session.last_activity_at);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::DesktopRole;
    use roostbot_core::ComputerId;

    fn new(computer_id: ComputerId, role: DesktopRole, started_at: &str) -> NewDesktopSession {
        NewDesktopSession {
            session_id: Uuid::now_v7(),
            computer_id,
            user_id: "alice".to_owned(),
            role,
            started_at: started_at.to_owned(),
            last_activity_at: started_at.to_owned(),
            ticket_hash: "hash".to_owned(),
            ticket_expires_at: "2026-01-01T00:01:00.000Z".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_second_control_is_a_conflict_but_views_stack() {
        let store = MemoryDesktopSessionStore::new();
        let computer_id = ComputerId::now();
        store
            .create(new(computer_id, DesktopRole::View, "t1"))
            .await
            .unwrap();
        store
            .create(new(computer_id, DesktopRole::View, "t2"))
            .await
            .unwrap();
        store
            .create(new(computer_id, DesktopRole::Control, "t3"))
            .await
            .unwrap();

        let err = store
            .create(new(computer_id, DesktopRole::Control, "t4"))
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
    }

    #[tokio::test]
    async fn release_is_idempotent_and_scoped_to_the_computer() {
        let store = MemoryDesktopSessionStore::new();
        let computer_id = ComputerId::now();
        let other = ComputerId::now();
        let session = store
            .create(new(computer_id, DesktopRole::View, "t1"))
            .await
            .unwrap();

        assert!(
            store
                .end(other, session.session_id, "released", "t2")
                .await
                .unwrap()
                .is_none(),
            "别的机器上的 session id 不能结束"
        );
        let ended = store
            .end(computer_id, session.session_id, "released", "t2")
            .await
            .unwrap()
            .expect("存在");
        assert_eq!(ended.end_reason.as_deref(), Some("released"));
        let again = store
            .end(computer_id, session.session_id, "taken_over", "t3")
            .await
            .unwrap()
            .expect("存在");
        assert_eq!(
            again.end_reason.as_deref(),
            Some("released"),
            "重复释放不覆盖原因"
        );
    }

    #[tokio::test]
    async fn recent_is_newest_first_and_truncated() {
        let store = MemoryDesktopSessionStore::new();
        let computer_id = ComputerId::now();
        for index in 0..3 {
            store
                .create(new(
                    computer_id,
                    DesktopRole::View,
                    &format!("2026-01-01T00:0{index}:00.000Z"),
                ))
                .await
                .unwrap();
        }
        let recent = store.recent(computer_id, 2).await.unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].started_at, "2026-01-01T00:02:00.000Z");
        assert_eq!(recent[1].started_at, "2026-01-01T00:01:00.000Z");
    }

    #[tokio::test]
    async fn touch_moves_active_sessions_only() {
        let store = MemoryDesktopSessionStore::new();
        let computer_id = ComputerId::now();
        let session = store
            .create(new(computer_id, DesktopRole::Control, "t1"))
            .await
            .unwrap();
        store
            .touch(computer_id, None, "2026-01-01T00:09:00.000Z")
            .await
            .unwrap();
        let active = store.active(computer_id).await.unwrap();
        assert_eq!(active[0].last_activity_at, "2026-01-01T00:09:00.000Z");

        store
            .end(computer_id, session.session_id, "released", "t2")
            .await
            .unwrap();
        store
            .touch(computer_id, None, "2026-01-01T01:00:00.000Z")
            .await
            .unwrap();
        let recent = store.recent(computer_id, 1).await.unwrap();
        assert_eq!(
            recent[0].last_activity_at, "2026-01-01T00:09:00.000Z",
            "已结束的会话不再刷新活动时间"
        );
    }

    #[tokio::test]
    async fn takeover_ends_only_the_active_control() {
        let store = MemoryDesktopSessionStore::new();
        let computer_id = ComputerId::now();
        let view = store
            .create(new(computer_id, DesktopRole::View, "t1"))
            .await
            .unwrap();
        let control = store
            .create(new(computer_id, DesktopRole::Control, "t2"))
            .await
            .unwrap();

        let ended = store
            .end_active_control(computer_id, "taken_over", "t3")
            .await
            .unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].session_id, control.session_id);
        assert_eq!(ended[0].end_reason.as_deref(), Some("taken_over"));
        assert_eq!(
            store.recent(computer_id, 10).await.unwrap().len(),
            2,
            "view 会话不受接管影响"
        );
        assert!(
            store
                .active(computer_id)
                .await
                .unwrap()
                .iter()
                .any(|session| session.session_id == view.session_id)
        );
    }
}

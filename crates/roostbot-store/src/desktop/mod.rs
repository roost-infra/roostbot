//! 桌面会话存储（迁移 `0041_desktop_sessions.sql`）。
//!
//! 仲裁规则本身在 API 层（`crates/roostbot-api/src/desktop.rs`）：view 多条、
//! control 独占、接管结束旧 control、空置 10 分钟惰性结束。这里只做三件事：
//!
//! 1. **事实**：会话行（角色 / 起止 / 结束原因 / ticket 哈希与过期时间）；
//! 2. **唯一性**：每台机器同时至多一条活跃 control（Postgres 是部分唯一索引，
//!    内存实现用同一判定），并发冲突翻成 [`StoreError::Conflict`]；
//! 3. **归属**：`computer_id` 是唯一入口，API 先校验机器归属（别人的机器 404）。
//!
//! ticket **原文永不落库**：只存 SHA-256 十六进制，校验在下一批的 WS 握手做。

pub mod memory;
pub mod pg;

pub use memory::MemoryDesktopSessionStore;
pub use pg::PgDesktopSessionStore;

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_core::ComputerId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;

/// control 空置多久自动结束（10 分钟）。
pub const CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// ticket 的 TTL（60 秒）。
pub const TICKET_TTL: Duration = Duration::from_secs(60);

/// ticket 的随机字节数（32B → base64url 43 字符）。
pub const TICKET_BYTES: usize = 32;

/// 历史会话最多回多少条（契约：最近 50）。
pub const DESKTOP_HISTORY_LIMIT: usize = 50;

/// 会话角色。`view` 可以多条并存；`control` 独占。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesktopRole {
    View,
    Control,
}

impl DesktopRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Control => "control",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "view" => Some(Self::View),
            "control" => Some(Self::Control),
            _ => None,
        }
    }

    /// 这个角色是不是独占的。
    #[must_use]
    pub const fn is_exclusive(self) -> bool {
        matches!(self, Self::Control)
    }
}

impl fmt::Display for DesktopRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 库里的一条桌面会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSession {
    pub session_id: Uuid,
    pub computer_id: ComputerId,
    pub user_id: String,
    pub role: DesktopRole,
    /// RFC 3339（UTC，毫秒）。
    pub started_at: String,
    /// 最后一次活动时间：control 的"空置"判定只看它。
    pub last_activity_at: String,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
    /// ticket 的 SHA-256（十六进制）。原文只在创建响应里出现一次。
    pub ticket_hash: String,
    pub ticket_expires_at: String,
}

impl DesktopSession {
    /// 还没结束。
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.ended_at.is_none()
    }
}

/// 新建一条会话的草稿。时间与 ticket 哈希由控制面生成（多副本 / 测试用同一套时钟形状）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDesktopSession {
    pub session_id: Uuid,
    pub computer_id: ComputerId,
    pub user_id: String,
    pub role: DesktopRole,
    pub started_at: String,
    pub last_activity_at: String,
    pub ticket_hash: String,
    pub ticket_expires_at: String,
}

/// 桌面会话存储接口。实现是 Postgres（生产）或内存（契约测试 / 无数据库开发）。
#[async_trait]
pub trait DesktopSessionStore: Send + Sync + fmt::Debug {
    /// 插入一条会话。该机器已有活跃 control 且新行也是 control →
    /// [`StoreError::Conflict`]（Postgres 靠 `desktop_sessions_one_control`）。
    async fn create(&self, new: NewDesktopSession) -> Result<DesktopSession, StoreError>;

    /// 最近 `limit` 条（含已结束），`started_at` 倒序。
    async fn recent(
        &self,
        computer_id: ComputerId,
        limit: usize,
    ) -> Result<Vec<DesktopSession>, StoreError>;

    /// 该机器还没结束的会话（view 多条 + control 至多一条）。
    async fn active(&self, computer_id: ComputerId) -> Result<Vec<DesktopSession>, StoreError>;

    /// 结束一条会话。行不存在 / 不属于这台机器 → `Ok(None)`；
    /// 已经结束 → 返回当前行（不覆盖 `end_reason`，释放是幂等的）。
    async fn end(
        &self,
        computer_id: ComputerId,
        session_id: Uuid,
        reason: &str,
        at: &str,
    ) -> Result<Option<DesktopSession>, StoreError>;

    /// 结束这台机器上所有活跃 control（接管 / 空置超时）。
    async fn end_active_control(
        &self,
        computer_id: ComputerId,
        reason: &str,
        at: &str,
    ) -> Result<Vec<DesktopSession>, StoreError>;

    /// 刷新活跃会话的活动时间；`session_id = None` 时刷这台机器所有活跃会话。
    async fn touch(
        &self,
        computer_id: ComputerId,
        session_id: Option<Uuid>,
        at: &str,
    ) -> Result<(), StoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_round_trip_through_db_strings() {
        for role in [DesktopRole::View, DesktopRole::Control] {
            assert_eq!(DesktopRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(DesktopRole::parse("admin"), None);
        assert!(!DesktopRole::View.is_exclusive());
        assert!(DesktopRole::Control.is_exclusive());
    }

    #[test]
    fn constants_match_the_contract() {
        assert_eq!(CONTROL_IDLE_TIMEOUT, Duration::from_secs(600));
        assert_eq!(TICKET_TTL, Duration::from_secs(60));
        assert_eq!(TICKET_BYTES, 32);
        assert_eq!(DESKTOP_HISTORY_LIMIT, 50);
    }
}

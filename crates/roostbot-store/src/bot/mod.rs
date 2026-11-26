//! 多智能体存储：bot / room / dm（迁移 `0010_bots.sql`）。
//!
//! 与 [`crate::ThreadStore`] 一样是**存储中立 trait**：实现见
//! [`crate::MemoryBotStore`] 与 [`crate::PgBotStore`]。
//!
//! 三条边界（`docs/batches/batch-06-multi-agent.md` §4）：
//! - **bot 是持久身份**，线程是它的会话；这里不存线程内容，只存身份与映射；
//! - 房间消息的正文在 `items` 里，`RoomRound` 只补"这一轮是谁发起、谁回答"；
//! - DM 的每段对话是一条 thread（[`DmThread`]），消息同时写投递账本
//!   [`DmMessage`] 供 `/dm/sent` 与 `/bots/messages` 读取。
//!
//! 时间戳统一 RFC 3339（UTC，毫秒，`Z`），与其它存储一致：同格式下字典序 = 时间序。

pub mod memory;
pub mod pg;

pub use memory::MemoryBotStore;
pub use pg::PgBotStore;

use async_trait::async_trait;
use roostbot_core::TurnId;
use thiserror::Error;
use uuid::Uuid;

use crate::rfc3339;

/// 一个 bot：用户可见的**持久身份**（不是线程，也不是引擎内的临时子代理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bot {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    /// `analyst` / `chief_of_staff`（后者由服务端派生，v1 不建）。
    pub role: String,
    pub runtime: String,
    pub model: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 一条 bot 的初始写入（时间戳由存储填）。
#[derive(Debug, Clone)]
pub struct NewBot {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub role: String,
    pub runtime: String,
    pub model: Option<String>,
}

impl NewBot {
    /// 只用于内存/PG 共用：带上当前时间构造读模型。
    #[must_use]
    pub fn into_bot(self, now: String) -> Bot {
        Bot {
            id: self.id,
            user_id: self.user_id,
            name: self.name,
            role: self.role,
            runtime: self.runtime,
            model: self.model,
            created_at: now.clone(),
            updated_at: now,
        }
    }
}

/// 一间房：一条共享日志 + 一组成员 bot。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Room {
    pub id: Uuid,
    pub owner_id: String,
    pub name: String,
    /// 房间唯一的会话线程（房间消息走 thread/turn/item）。
    pub thread_id: roostbot_core::ThreadId,
    pub created_at: String,
    pub updated_at: String,
}

/// 一轮房间消息的 sender 投影元数据（正文仍在 items）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomRound {
    pub room_id: Uuid,
    pub round_id: TurnId,
    pub user_id: String,
    pub bot_id: Option<Uuid>,
}

/// 一对 bot 的私信会话线程映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmThread {
    pub id: Uuid,
    pub thread_id: roostbot_core::ThreadId,
    pub bot_a_id: Uuid,
    pub bot_b_id: Uuid,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmContactStatus {
    Pending,
    Accepted,
    Blocked,
}

impl DmContactStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Blocked => "blocked",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "accepted" => Some(Self::Accepted),
            "blocked" => Some(Self::Blocked),
            _ => None,
        }
    }
}

impl std::fmt::Display for DmContactStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个方向上的联系人记录（A→B 与 B→A 各一行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmContact {
    pub id: Uuid,
    pub owner_user_id: String,
    pub bot_id: Uuid,
    pub peer_bot_id: Uuid,
    pub status: DmContactStatus,
    pub invite_id: Option<Uuid>,
    /// 发起这条请求的 bot id（用来区分"我发出的"与"待我接受的"）。
    pub initiated_by: Uuid,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmInviteStatus {
    Active,
    Revoked,
    Expired,
}

impl DmInviteStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "revoked" => Some(Self::Revoked),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

impl std::fmt::Display for DmInviteStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 邀请：一个 bot 对外发出的一次性名片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmInvite {
    pub id: Uuid,
    pub bot_id: Uuid,
    pub created_by: String,
    pub token: String,
    pub expires_at: Option<String>,
    pub max_uses: u32,
    pub uses: u32,
    pub status: DmInviteStatus,
    pub created_at: String,
}

/// 投递账本里的一条私信。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmMessage {
    pub id: Uuid,
    pub thread_id: roostbot_core::ThreadId,
    pub from_bot_id: Uuid,
    pub to_bot_id: Uuid,
    pub from_user_id: String,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

#[derive(Debug, Error)]
pub enum BotStoreError {
    #[error("资源不存在: {0}")]
    NotFound(Uuid),
    #[error("资源冲突: {0}")]
    Conflict(String),
    #[error("bot 存储不可用: {0}")]
    Unavailable(String),
}

/// bot / room / dm 的存储接口。
///
/// 一个 trait 而不是三个：三块共享 "bot 身份" 这一份事实（房间成员、联系人、
/// 私信都要按 bot 归属做过滤），拆开会让每个实现互相调用。
#[async_trait]
pub trait BotStore: Send + Sync + std::fmt::Debug {
    // ---------------------------------------------------------------- bots

    /// 建 bot。同一用户下活 bot 重名 → [`BotStoreError::Conflict`]。
    async fn create_bot(&self, bot: NewBot) -> Result<Bot, BotStoreError>;
    /// 读 bot；软删的一律当作不存在。
    async fn get_bot(&self, bot_id: Uuid) -> Result<Option<Bot>, BotStoreError>;
    async fn list_bots(&self, user_id: &str, limit: usize) -> Result<Vec<Bot>, BotStoreError>;
    /// 整体覆写可编辑字段（name / role / runtime / model），刷新 `updated_at`。
    async fn update_bot(&self, bot: Bot) -> Result<Bot, BotStoreError>;
    /// 软删；只有 owner 能删。`false` = 不存在、不属于该用户或已删。
    async fn delete_bot(&self, bot_id: Uuid, user_id: &str) -> Result<bool, BotStoreError>;

    // --------------------------------------------------------------- rooms

    /// 建房间并一次写入初始成员。
    async fn create_room(&self, room: Room, members: &[Uuid]) -> Result<Room, BotStoreError>;
    async fn get_room(&self, room_id: Uuid) -> Result<Option<Room>, BotStoreError>;
    /// 访问判定：owner 本人，或拥有房间里任一活 bot。
    async fn room_for_user(
        &self,
        room_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Room>, BotStoreError>;
    async fn list_rooms(&self, user_id: &str, limit: usize) -> Result<Vec<Room>, BotStoreError>;
    async fn update_room(&self, room_id: Uuid, name: &str) -> Result<Room, BotStoreError>;
    /// 幂等加人。
    async fn add_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<(), BotStoreError>;
    /// 移除成员；`false` = 本来就不在。
    async fn remove_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<bool, BotStoreError>;
    /// 成员按加入顺序（第一个是默认回答者）。
    async fn room_members(&self, room_id: Uuid) -> Result<Vec<Uuid>, BotStoreError>;
    /// 记一轮房间消息的 sender 元数据（幂等）。
    async fn add_round(&self, round: RoomRound) -> Result<(), BotStoreError>;
    async fn room_rounds(&self, room_id: Uuid) -> Result<Vec<RoomRound>, BotStoreError>;

    // ------------------------------------------------------------------ dm

    /// 一对 bot 的会话线程；不存在返回 `None`。
    async fn dm_thread_for(
        &self,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<Option<DmThread>, BotStoreError>;
    /// 幂等建立会话线程映射（已存在时返回已有行，传入的 `thread_id` 被忽略）。
    async fn ensure_dm_thread(
        &self,
        thread_id: roostbot_core::ThreadId,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<DmThread, BotStoreError>;

    async fn create_invite(&self, invite: DmInvite) -> Result<DmInvite, BotStoreError>;
    async fn get_invite(&self, invite_id: Uuid) -> Result<Option<DmInvite>, BotStoreError>;
    async fn list_invites(&self, bot_id: Uuid) -> Result<Vec<DmInvite>, BotStoreError>;
    /// 撤销；只有 bot owner 或邀请创建者能撤。`false` = 不存在/无权/已撤销。
    async fn revoke_invite(&self, invite_id: Uuid, user_id: &str) -> Result<bool, BotStoreError>;

    /// 幂等写联系人（状态迁移的唯一入口）。
    async fn upsert_contact(&self, contact: DmContact) -> Result<DmContact, BotStoreError>;
    async fn get_contact(
        &self,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<Option<DmContact>, BotStoreError>;
    async fn list_contacts(
        &self,
        user_id: &str,
        status: Option<DmContactStatus>,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError>;
    /// 待我接受的请求（pending 且发起方不是自己）。
    async fn list_requests(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError>;
    /// 接受：两个方向同时 pending → accepted。
    async fn accept_contact(&self, bot_id: Uuid, peer_bot_id: Uuid) -> Result<bool, BotStoreError>;
    /// 拒绝：删掉两个方向的 pending 行。
    async fn decline_contact(&self, bot_id: Uuid, peer_bot_id: Uuid)
    -> Result<bool, BotStoreError>;

    async fn create_message(&self, message: DmMessage) -> Result<DmMessage, BotStoreError>;
    /// 与该用户相关的私信（收 + 发），新的在前。
    async fn list_messages_for_user(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError>;
    /// 该用户发出的私信，新的在前。
    async fn list_sent_messages(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError>;
}

/// 当前时间（与其它存储同一个形状）。
pub(crate) fn now_rfc3339() -> String {
    rfc3339(chrono::Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_status_round_trips() {
        for status in [
            DmContactStatus::Pending,
            DmContactStatus::Accepted,
            DmContactStatus::Blocked,
        ] {
            assert_eq!(DmContactStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(DmContactStatus::parse("stranger"), None);
    }

    #[test]
    fn invite_status_round_trips() {
        for status in [
            DmInviteStatus::Active,
            DmInviteStatus::Revoked,
            DmInviteStatus::Expired,
        ] {
            assert_eq!(DmInviteStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(DmInviteStatus::parse("nope"), None);
    }
}

//! bot / room / dm 的内存实现：契约测试与本地无数据库模式。
//!
//! 语义与 Postgres 实现保持一致：
//! - bot 软删：行还在（`deleted` 集合），读接口过滤；名字因此可复用；
//! - 房间访问判定：owner 或"拥有房间里任一活 bot"；
//! - 联系人每个方向一行，accept/decline 同时改两个方向（CAS 等价物是锁内判断）；
//! - 一对 bot 只有一条 DM 线程（有序 pair）。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use roostbot_core::ThreadId;
use uuid::Uuid;

use super::{
    Bot, BotStatus, BotStore, BotStoreError, BotVersion, DmContact, DmContactStatus, DmInvite,
    DmInviteStatus, DmMessage, DmThread, NewBot, ROLE_ANALYST, ROLE_CHIEF_OF_STAFF, Room,
    RoomRound, bot_version_changes, now_rfc3339,
};

#[derive(Debug, Default)]
pub struct MemoryBotStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    bots: HashMap<Uuid, Bot>,
    deleted: HashSet<Uuid>,
    /// 编辑审计（只追加；软删的 bot 的版本行仍在这里，与 PG 的保留策略一致）。
    versions: Vec<BotVersion>,
    rooms: HashMap<Uuid, Room>,
    /// 成员按加入顺序保存（第一个是默认回答者）。
    members: HashMap<Uuid, Vec<Uuid>>,
    rounds: HashMap<Uuid, Vec<RoomRound>>,
    /// 有序 pair `(min, max)`。
    dm_threads: HashMap<(Uuid, Uuid), DmThread>,
    invites: HashMap<Uuid, DmInvite>,
    contacts: HashMap<(Uuid, Uuid), DmContact>,
    messages: Vec<DmMessage>,
}

impl MemoryBotStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("bot 存储锁未被毒化")
    }
}

impl Inner {
    /// 名字冲突判定（与 PG 的 `bots_name_per_user` 一致）。
    ///
    /// `named` 为真时只和**用户命名**的 analyst 比较：派生 CoS 由服务端命名，
    /// 不占用用户的命名空间，也不算"这个名字被占了"。
    fn name_taken(
        &self,
        user_id: &str,
        name: &str,
        named: bool,
        exclude: Option<Uuid>,
    ) -> Option<Uuid> {
        if !named {
            return None;
        }
        self.bots
            .values()
            .find(|existing| {
                existing.user_id == user_id
                    && existing.name == name
                    && existing.role == ROLE_ANALYST
                    && Some(existing.id) != exclude
                    && !self.deleted.contains(&existing.id)
            })
            .map(|existing| existing.id)
    }
}

/// 有序 pair：DM 线程 / 联系人只认 (min, max)。
fn ordered(bot_x: Uuid, bot_y: Uuid) -> (Uuid, Uuid) {
    if bot_x <= bot_y {
        (bot_x, bot_y)
    } else {
        (bot_y, bot_x)
    }
}

/// bot 的 owner；已软删 / 不存在返回 `None`。
fn owner_of(inner: &Inner, bot_id: Uuid) -> Option<&str> {
    if inner.deleted.contains(&bot_id) {
        return None;
    }
    inner.bots.get(&bot_id).map(|bot| bot.user_id.as_str())
}

impl Inner {
    fn owns_bot(&self, user_id: &str, bot_id: Uuid) -> bool {
        owner_of(self, bot_id) == Some(user_id)
    }
}

#[async_trait]
impl BotStore for MemoryBotStore {
    async fn create_bot(&self, bot: NewBot) -> Result<Bot, BotStoreError> {
        let mut inner = self.lock();
        // 与 PG 的 `bots_name_per_user`（`role = 'analyst'`）一致：CoS 由服务端命名，
        // 不占用用户命名空间。
        if let Some(existing) =
            inner.name_taken(&bot.user_id, &bot.name, bot.role == ROLE_ANALYST, None)
        {
            return Err(BotStoreError::Conflict(format!(
                "用户 {} 已有名为 {} 的 bot（{}）",
                bot.user_id, bot.name, existing
            )));
        }
        let bot = bot.into_bot(now_rfc3339());
        inner.bots.insert(bot.id, bot.clone());
        Ok(bot)
    }

    async fn get_bot(&self, bot_id: Uuid) -> Result<Option<Bot>, BotStoreError> {
        let inner = self.lock();
        if inner.deleted.contains(&bot_id) {
            return Ok(None);
        }
        Ok(inner.bots.get(&bot_id).cloned())
    }

    async fn bot_for_user(
        &self,
        user_id: &str,
        bot_id: Uuid,
    ) -> Result<Option<Bot>, BotStoreError> {
        Ok(self
            .get_bot(bot_id)
            .await?
            .filter(|bot| bot.user_id == user_id))
    }

    async fn list_bots(&self, user_id: &str, limit: usize) -> Result<Vec<Bot>, BotStoreError> {
        let inner = self.lock();
        let mut bots: Vec<Bot> = inner
            .bots
            .values()
            .filter(|bot| bot.user_id == user_id && !inner.deleted.contains(&bot.id))
            .cloned()
            .collect();
        bots.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then(right.id.cmp(&left.id))
        });
        bots.truncate(limit);
        Ok(bots)
    }

    async fn list_all_bots(&self, limit: usize) -> Result<Vec<Bot>, BotStoreError> {
        let inner = self.lock();
        let mut bots: Vec<Bot> = inner
            .bots
            .values()
            .filter(|bot| !inner.deleted.contains(&bot.id))
            .cloned()
            .collect();
        // 与 PG 的 `order by created_at, id` 一致：修复顺序确定，日志可复现。
        bots.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then(left.id.cmp(&right.id))
        });
        bots.truncate(limit);
        Ok(bots)
    }

    async fn update_bot(&self, bot: Bot, actor: &str) -> Result<Bot, BotStoreError> {
        let mut inner = self.lock();
        if inner.deleted.contains(&bot.id) || !inner.bots.contains_key(&bot.id) {
            return Err(BotStoreError::NotFound(bot.id));
        }
        if let Some(existing) = inner.name_taken(
            &bot.user_id,
            &bot.name,
            bot.role == ROLE_ANALYST,
            Some(bot.id),
        ) {
            return Err(BotStoreError::Conflict(format!(
                "用户 {} 已有名为 {} 的 bot（{}）",
                bot.user_id, bot.name, existing
            )));
        }
        // 与 PG 的 `for update` 等价：锁内 diff，别的写者不能插在"读当前行"和"写版本"之间。
        let current = inner
            .bots
            .get(&bot.id)
            .cloned()
            .ok_or(BotStoreError::NotFound(bot.id))?;
        let changes = bot_version_changes(&current, &bot);
        let now = now_rfc3339();
        for (field, value) in changes {
            inner.versions.push(BotVersion {
                id: Uuid::now_v7(),
                bot_id: bot.id,
                field: field.to_owned(),
                value,
                actor: actor.to_owned(),
                created_at: now.clone(),
            });
        }
        let existing = inner
            .bots
            .get_mut(&bot.id)
            .ok_or(BotStoreError::NotFound(bot.id))?;
        // 整体覆写（与 PG 的 `update` 一致）：可编辑字段就是身份层的全部列。
        existing.workspace_id = bot.workspace_id;
        existing.name = bot.name;
        existing.role = bot.role;
        existing.runtime = bot.runtime;
        existing.persona = bot.persona;
        existing.avatar = bot.avatar;
        existing.provider = bot.provider;
        existing.model = bot.model;
        existing.skills = bot.skills;
        existing.tools_allow = bot.tools_allow;
        existing.tools_deny = bot.tools_deny;
        existing.approval = bot.approval;
        existing.memory_scopes = bot.memory_scopes;
        existing.status = bot.status;
        existing.primary_thread_id = bot.primary_thread_id;
        existing.updated_at = now;
        Ok(existing.clone())
    }

    async fn list_bot_versions(
        &self,
        bot_id: Uuid,
        limit: usize,
    ) -> Result<Vec<BotVersion>, BotStoreError> {
        let mut versions: Vec<BotVersion> = self
            .lock()
            .versions
            .iter()
            .filter(|version| version.bot_id == bot_id)
            .cloned()
            .collect();
        // 与 PG 的 `order by created_at desc, id desc` 一致：一次修改的多行同时间戳，
        // 靠 id 保持确定性。
        versions.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then(right.id.cmp(&left.id))
        });
        versions.truncate(limit);
        Ok(versions)
    }

    async fn default_bot_for_workspace(
        &self,
        workspace_id: Uuid,
        role: &str,
    ) -> Result<Option<Bot>, BotStoreError> {
        let inner = self.lock();
        let mut candidates: Vec<&Bot> = inner
            .bots
            .values()
            .filter(|bot| {
                bot.workspace_id == Some(workspace_id)
                    && bot.role == role
                    && !inner.deleted.contains(&bot.id)
            })
            .collect();
        // 与 PG 的 `order by created_at, id` 一致：默认身份必须确定。
        candidates.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then(left.id.cmp(&right.id))
        });
        Ok(candidates.first().map(|bot| (*bot).clone()))
    }

    async fn ensure_chief_of_staff(&self, bot: NewBot) -> Result<Bot, BotStoreError> {
        let mut inner = self.lock();
        // 近路：已经有活的 CoS（锁内判断，对应 PG 的 on conflict 输赢两支）。
        if let Some(existing) = inner
            .bots
            .values()
            .find(|existing| {
                existing.user_id == bot.user_id
                    && existing.role == ROLE_CHIEF_OF_STAFF
                    && !inner.deleted.contains(&existing.id)
            })
            .cloned()
        {
            return Ok(existing);
        }
        let bot = bot.into_bot(now_rfc3339());
        inner.bots.insert(bot.id, bot.clone());
        Ok(bot)
    }

    async fn set_primary_thread(
        &self,
        bot_id: Uuid,
        thread_id: ThreadId,
    ) -> Result<bool, BotStoreError> {
        let mut inner = self.lock();
        if inner.deleted.contains(&bot_id) {
            return Ok(false);
        }
        let now = now_rfc3339();
        let Some(bot) = inner.bots.get_mut(&bot_id) else {
            return Ok(false);
        };
        // 与 PG 的 `where primary_thread_id is null` 一致：只在为空时写。
        if bot.primary_thread_id.is_some() {
            return Ok(false);
        }
        bot.primary_thread_id = Some(thread_id.as_uuid());
        bot.updated_at = now;
        Ok(true)
    }

    async fn clear_primary_thread(&self, thread_id: ThreadId) -> Result<u64, BotStoreError> {
        let mut inner = self.lock();
        let now = now_rfc3339();
        let mut cleared = 0_u64;
        for bot in inner.bots.values_mut() {
            if bot.primary_thread_id == Some(thread_id.as_uuid()) {
                bot.primary_thread_id = None;
                bot.updated_at.clone_from(&now);
                cleared += 1;
            }
        }
        Ok(cleared)
    }

    async fn delete_bot(&self, bot_id: Uuid, user_id: &str) -> Result<bool, BotStoreError> {
        let mut inner = self.lock();
        let owned = inner
            .bots
            .get(&bot_id)
            .is_some_and(|bot| bot.user_id == user_id)
            && !inner.deleted.contains(&bot_id);
        if !owned {
            return Ok(false);
        }
        inner.deleted.insert(bot_id);
        // 与 PG 一致：软删同时收成 `paused`，删掉的 bot 不能"还在回答"。
        if let Some(bot) = inner.bots.get_mut(&bot_id) {
            bot.status = BotStatus::Paused;
        }
        Ok(true)
    }

    async fn create_room(&self, room: Room, members: &[Uuid]) -> Result<Room, BotStoreError> {
        let mut inner = self.lock();
        if inner.rooms.contains_key(&room.id) {
            return Err(BotStoreError::Conflict(format!("房间已存在: {}", room.id)));
        }
        let now = now_rfc3339();
        let room = Room {
            created_at: now.clone(),
            updated_at: now,
            ..room
        };
        inner.rooms.insert(room.id, room.clone());
        let mut seen = HashSet::new();
        let unique: Vec<Uuid> = members
            .iter()
            .copied()
            .filter(|bot_id| seen.insert(*bot_id))
            .collect();
        inner.members.insert(room.id, unique);
        Ok(room)
    }

    async fn get_room(&self, room_id: Uuid) -> Result<Option<Room>, BotStoreError> {
        Ok(self.lock().rooms.get(&room_id).cloned())
    }

    async fn room_for_user(
        &self,
        room_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Room>, BotStoreError> {
        let inner = self.lock();
        let Some(room) = inner.rooms.get(&room_id) else {
            return Ok(None);
        };
        let member = inner.members.get(&room_id).is_some_and(|members| {
            members
                .iter()
                .any(|bot_id| inner.owns_bot(user_id, *bot_id))
        });
        Ok((room.owner_id == user_id || member).then(|| room.clone()))
    }

    async fn list_rooms(&self, user_id: &str, limit: usize) -> Result<Vec<Room>, BotStoreError> {
        let inner = self.lock();
        let mut rooms: Vec<Room> = inner
            .rooms
            .values()
            .filter(|room| {
                room.owner_id == user_id
                    || inner.members.get(&room.id).is_some_and(|members| {
                        members
                            .iter()
                            .any(|bot_id| inner.owns_bot(user_id, *bot_id))
                    })
            })
            .cloned()
            .collect();
        rooms.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then(right.id.cmp(&left.id))
        });
        rooms.truncate(limit);
        Ok(rooms)
    }

    async fn update_room(&self, room_id: Uuid, name: &str) -> Result<Room, BotStoreError> {
        let mut inner = self.lock();
        let room = inner
            .rooms
            .get_mut(&room_id)
            .ok_or(BotStoreError::NotFound(room_id))?;
        name.clone_into(&mut room.name);
        room.updated_at = now_rfc3339();
        Ok(room.clone())
    }

    async fn add_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<(), BotStoreError> {
        let mut inner = self.lock();
        if !inner.rooms.contains_key(&room_id) {
            return Err(BotStoreError::NotFound(room_id));
        }
        let members = inner.members.entry(room_id).or_default();
        if !members.contains(&bot_id) {
            members.push(bot_id);
        }
        if let Some(room) = inner.rooms.get_mut(&room_id) {
            room.updated_at = now_rfc3339();
        }
        Ok(())
    }

    async fn remove_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<bool, BotStoreError> {
        let mut inner = self.lock();
        let Some(members) = inner.members.get_mut(&room_id) else {
            return Ok(false);
        };
        let before = members.len();
        members.retain(|id| *id != bot_id);
        let removed = members.len() != before;
        if removed && let Some(room) = inner.rooms.get_mut(&room_id) {
            room.updated_at = now_rfc3339();
        }
        Ok(removed)
    }

    async fn room_members(&self, room_id: Uuid) -> Result<Vec<Uuid>, BotStoreError> {
        Ok(self
            .lock()
            .members
            .get(&room_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn add_round(&self, round: RoomRound) -> Result<(), BotStoreError> {
        let mut inner = self.lock();
        if !inner.rooms.contains_key(&round.room_id) {
            return Err(BotStoreError::NotFound(round.room_id));
        }
        let rounds = inner.rounds.entry(round.room_id).or_default();
        if !rounds
            .iter()
            .any(|existing| existing.round_id == round.round_id)
        {
            rounds.push(round);
        }
        Ok(())
    }

    async fn room_rounds(&self, room_id: Uuid) -> Result<Vec<RoomRound>, BotStoreError> {
        Ok(self
            .lock()
            .rounds
            .get(&room_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn dm_thread_for(
        &self,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<Option<DmThread>, BotStoreError> {
        Ok(self.lock().dm_threads.get(&ordered(bot_x, bot_y)).cloned())
    }

    async fn ensure_dm_thread(
        &self,
        thread_id: ThreadId,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<DmThread, BotStoreError> {
        let mut inner = self.lock();
        let key = ordered(bot_x, bot_y);
        if let Some(existing) = inner.dm_threads.get(&key) {
            return Ok(existing.clone());
        }
        let thread = DmThread {
            id: Uuid::now_v7(),
            thread_id,
            bot_a_id: key.0,
            bot_b_id: key.1,
            created_at: now_rfc3339(),
        };
        inner.dm_threads.insert(key, thread.clone());
        Ok(thread)
    }

    async fn create_invite(&self, invite: DmInvite) -> Result<DmInvite, BotStoreError> {
        let mut inner = self.lock();
        if !inner.bots.contains_key(&invite.bot_id) {
            return Err(BotStoreError::NotFound(invite.bot_id));
        }
        let invite = DmInvite {
            created_at: now_rfc3339(),
            ..invite
        };
        inner.invites.insert(invite.id, invite.clone());
        Ok(invite)
    }

    async fn get_invite(&self, invite_id: Uuid) -> Result<Option<DmInvite>, BotStoreError> {
        Ok(self.lock().invites.get(&invite_id).cloned())
    }

    async fn list_invites(&self, bot_id: Uuid) -> Result<Vec<DmInvite>, BotStoreError> {
        let inner = self.lock();
        let mut invites: Vec<DmInvite> = inner
            .invites
            .values()
            .filter(|invite| invite.bot_id == bot_id)
            .cloned()
            .collect();
        invites.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then(right.id.cmp(&left.id))
        });
        Ok(invites)
    }

    async fn revoke_invite(&self, invite_id: Uuid, user_id: &str) -> Result<bool, BotStoreError> {
        let mut inner = self.lock();
        let Some(invite) = inner.invites.get(&invite_id) else {
            return Ok(false);
        };
        let allowed = invite.created_by == user_id || inner.owns_bot(user_id, invite.bot_id);
        if !allowed || invite.status != DmInviteStatus::Active {
            return Ok(false);
        }
        if let Some(invite) = inner.invites.get_mut(&invite_id) {
            invite.status = DmInviteStatus::Revoked;
        }
        Ok(true)
    }

    async fn upsert_contact(&self, contact: DmContact) -> Result<DmContact, BotStoreError> {
        let mut inner = self.lock();
        let key = (contact.bot_id, contact.peer_bot_id);
        let now = now_rfc3339();
        if let Some(existing) = inner.contacts.get_mut(&key) {
            existing.status = contact.status;
            existing.invite_id = contact.invite_id.or(existing.invite_id);
            existing.updated_at = now;
            return Ok(existing.clone());
        }
        let contact = DmContact {
            created_at: now.clone(),
            updated_at: now,
            ..contact
        };
        inner.contacts.insert(key, contact.clone());
        Ok(contact)
    }

    async fn get_contact(
        &self,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<Option<DmContact>, BotStoreError> {
        Ok(self.lock().contacts.get(&(bot_id, peer_bot_id)).cloned())
    }

    async fn list_contacts(
        &self,
        user_id: &str,
        status: Option<DmContactStatus>,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError> {
        let inner = self.lock();
        let mut contacts: Vec<DmContact> = inner
            .contacts
            .values()
            .filter(|contact| {
                contact.owner_user_id == user_id
                    && status.is_none_or(|status| contact.status == status)
            })
            .cloned()
            .collect();
        contacts.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then(right.id.cmp(&left.id))
        });
        contacts.truncate(limit);
        Ok(contacts)
    }

    async fn list_requests(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError> {
        let inner = self.lock();
        let mut requests: Vec<DmContact> = inner
            .contacts
            .values()
            .filter(|contact| {
                contact.owner_user_id == user_id
                    && contact.status == DmContactStatus::Pending
                    && contact.initiated_by != contact.bot_id
            })
            .cloned()
            .collect();
        requests.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then(right.id.cmp(&left.id))
        });
        requests.truncate(limit);
        Ok(requests)
    }

    async fn accept_contact(&self, bot_id: Uuid, peer_bot_id: Uuid) -> Result<bool, BotStoreError> {
        let mut inner = self.lock();
        let now = now_rfc3339();
        let mut changed = false;
        for contact in inner.contacts.values_mut() {
            let pair = (contact.bot_id, contact.peer_bot_id);
            if (pair == (bot_id, peer_bot_id) || pair == (peer_bot_id, bot_id))
                && contact.status == DmContactStatus::Pending
            {
                contact.status = DmContactStatus::Accepted;
                contact.updated_at.clone_from(&now);
                changed = true;
            }
        }
        Ok(changed)
    }

    async fn decline_contact(
        &self,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<bool, BotStoreError> {
        let mut inner = self.lock();
        let before = inner.contacts.len();
        inner.contacts.retain(|pair, contact| {
            !(contact.status == DmContactStatus::Pending
                && (*pair == (bot_id, peer_bot_id) || *pair == (peer_bot_id, bot_id)))
        });
        Ok(inner.contacts.len() != before)
    }

    async fn create_message(&self, message: DmMessage) -> Result<DmMessage, BotStoreError> {
        let mut inner = self.lock();
        let message = DmMessage {
            created_at: now_rfc3339(),
            ..message
        };
        inner.messages.push(message.clone());
        Ok(message)
    }

    async fn list_messages_for_user(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError> {
        let inner = self.lock();
        Ok(Self::sorted_messages(
            inner
                .messages
                .iter()
                .filter(|message| {
                    inner.owns_bot(user_id, message.from_bot_id)
                        || inner.owns_bot(user_id, message.to_bot_id)
                })
                .cloned()
                .collect(),
            limit,
        ))
    }

    async fn list_sent_messages(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError> {
        let inner = self.lock();
        Ok(Self::sorted_messages(
            inner
                .messages
                .iter()
                .filter(|message| inner.owns_bot(user_id, message.from_bot_id))
                .cloned()
                .collect(),
            limit,
        ))
    }
}

impl MemoryBotStore {
    fn sorted_messages(mut messages: Vec<DmMessage>, limit: usize) -> Vec<DmMessage> {
        messages.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then(right.id.cmp(&left.id))
        });
        messages.truncate(limit);
        messages
    }
}

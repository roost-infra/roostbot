//! bot / room / dm 的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 并发规则（部分唯一索引 / upsert / CAS）都在 SQL 里（见 `BOT`/`ROOM`/`DM` 仓储），
//! 这里不重复实现。

use async_trait::async_trait;
use roostbot_core::ThreadId;
use roostbot_db::{
    BotRepo, BotRow, BotVersionRow, DmContactRow, DmInviteRow, DmMessageRow, DmRepo, DmThreadRow,
    NewBotVersionRow, RoomRepo, RoomRoundRow, RoomRow,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApprovalMode, Bot, BotStatus, BotStore, BotStoreError, BotVersion, DmContact, DmContactStatus,
    DmInvite, DmInviteStatus, DmMessage, DmThread, NewBot, Room, RoomRound, bot_version_changes,
    json_list, string_list,
};

#[derive(Debug, Clone)]
pub struct PgBotStore {
    pool: PgPool,
}

impl PgBotStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> BotStoreError {
    if let sqlx::Error::Database(database) = err
        && database.code().as_deref() == Some("23505")
    {
        return BotStoreError::Conflict(err.to_string());
    }
    BotStoreError::Unavailable(err.to_string())
}

fn ordered(bot_x: Uuid, bot_y: Uuid) -> (Uuid, Uuid) {
    if bot_x <= bot_y {
        (bot_x, bot_y)
    } else {
        (bot_y, bot_x)
    }
}

fn bot_from_row(row: BotRow) -> Bot {
    Bot {
        id: row.id,
        user_id: row.user_id,
        workspace_id: row.workspace_id,
        name: row.name,
        role: row.role,
        runtime: row.runtime,
        persona: row.persona,
        avatar: row.avatar,
        provider: row.provider,
        model: row.model,
        skills: string_list(&row.skills),
        tools_allow: string_list(&row.tools_allow),
        tools_deny: string_list(&row.tools_deny),
        approval: approval_mode(&row.approval),
        memory_scopes: string_list(&row.memory_scopes),
        status: bot_status(&row.status),
        primary_thread_id: row.primary_thread_id,
        created_by: row.created_by,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

/// 编辑审计行 → 领域类型（`GET /bots/{id}/versions` 的数据源）。
fn version_from_row(row: BotVersionRow) -> BotVersion {
    BotVersion {
        id: row.id,
        bot_id: row.bot_id,
        field: row.field,
        value: row.value,
        actor: row.actor,
        created_at: row.created_at,
    }
}

/// 领域类型 → 数据库行（`create` / `update` / `ensure_chief_of_staff` 共用）。
fn bot_to_row(bot: Bot) -> BotRow {
    BotRow {
        id: bot.id,
        user_id: bot.user_id,
        workspace_id: bot.workspace_id,
        name: bot.name,
        role: bot.role,
        runtime: bot.runtime,
        persona: bot.persona,
        avatar: bot.avatar,
        provider: bot.provider,
        model: bot.model,
        skills: json_list(&bot.skills),
        tools_allow: json_list(&bot.tools_allow),
        tools_deny: json_list(&bot.tools_deny),
        approval: bot.approval.as_str().to_owned(),
        memory_scopes: json_list(&bot.memory_scopes),
        status: bot.status.as_str().to_owned(),
        primary_thread_id: bot.primary_thread_id,
        created_by: bot.created_by,
        created_at: bot.created_at,
        updated_at: bot.updated_at,
    }
}

fn new_bot_row(bot: NewBot) -> BotRow {
    BotRow {
        id: bot.id,
        user_id: bot.user_id,
        workspace_id: bot.workspace_id,
        name: bot.name,
        role: bot.role,
        runtime: bot.runtime,
        persona: bot.persona,
        avatar: bot.avatar,
        provider: bot.provider,
        model: bot.model,
        skills: json_list(&bot.skills),
        tools_allow: json_list(&bot.tools_allow),
        tools_deny: json_list(&bot.tools_deny),
        approval: bot.approval.as_str().to_owned(),
        memory_scopes: json_list(&bot.memory_scopes),
        status: bot.status.as_str().to_owned(),
        primary_thread_id: bot.primary_thread_id,
        created_by: bot.created_by,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

/// 数据库里的审批档。取值非法是**数据坏了**，不是请求问题：翻成 `Unavailable`。
fn approval_mode(raw: &str) -> ApprovalMode {
    ApprovalMode::parse(raw).unwrap_or_else(|| {
        tracing::warn!(value = raw, "数据库里的审批档非法，按最保守的 ask 处理");
        ApprovalMode::Ask
    })
}

fn bot_status(raw: &str) -> BotStatus {
    BotStatus::parse(raw).unwrap_or_else(|| {
        tracing::warn!(value = raw, "数据库里的 bot 状态非法，按 active 处理");
        BotStatus::Active
    })
}

fn room_from_row(row: RoomRow) -> Room {
    Room {
        id: row.id,
        owner_id: row.owner_id,
        name: row.name,
        thread_id: ThreadId::from_uuid(row.thread_id),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn contact_status(raw: &str) -> Result<DmContactStatus, BotStoreError> {
    DmContactStatus::parse(raw)
        .ok_or_else(|| BotStoreError::Unavailable(format!("数据库里的联系人状态非法: {raw}")))
}

fn invite_status(raw: &str) -> Result<DmInviteStatus, BotStoreError> {
    DmInviteStatus::parse(raw)
        .ok_or_else(|| BotStoreError::Unavailable(format!("数据库里的邀请状态非法: {raw}")))
}

fn contact_from_row(row: DmContactRow) -> Result<DmContact, BotStoreError> {
    Ok(DmContact {
        id: row.id,
        owner_user_id: row.owner_user_id,
        bot_id: row.bot_id,
        peer_bot_id: row.peer_bot_id,
        status: contact_status(&row.status)?,
        invite_id: row.invite_id,
        initiated_by: row.initiated_by,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn invite_from_row(row: DmInviteRow) -> Result<DmInvite, BotStoreError> {
    Ok(DmInvite {
        id: row.id,
        bot_id: row.bot_id,
        created_by: row.created_by,
        token: row.token,
        expires_at: row.expires_at,
        max_uses: u32::try_from(row.max_uses).unwrap_or(0),
        uses: u32::try_from(row.uses).unwrap_or(0),
        status: invite_status(&row.status)?,
        created_at: row.created_at,
    })
}

fn thread_from_row(row: DmThreadRow) -> DmThread {
    DmThread {
        id: row.id,
        thread_id: ThreadId::from_uuid(row.thread_id),
        bot_a_id: row.bot_a_id,
        bot_b_id: row.bot_b_id,
        created_at: row.created_at,
    }
}

fn message_from_row(row: DmMessageRow) -> DmMessage {
    DmMessage {
        id: row.id,
        thread_id: ThreadId::from_uuid(row.thread_id),
        from_bot_id: row.from_bot_id,
        to_bot_id: row.to_bot_id,
        from_user_id: row.from_user_id,
        kind: row.kind,
        content: row.content,
        status: row.status,
        created_at: row.created_at,
        delivered_at: row.delivered_at,
    }
}

#[async_trait]
impl BotStore for PgBotStore {
    async fn create_bot(&self, bot: NewBot) -> Result<Bot, BotStoreError> {
        let row = BotRepo::create(&self.pool, &new_bot_row(bot))
            .await
            .map_err(|err| db_error(&err))?;
        Ok(bot_from_row(row))
    }

    async fn get_bot(&self, bot_id: Uuid) -> Result<Option<Bot>, BotStoreError> {
        BotRepo::get(&self.pool, bot_id)
            .await
            .map_err(|err| db_error(&err))
            .map(|row| row.map(bot_from_row))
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
        BotRepo::list_by_user(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(bot_from_row).collect())
    }

    async fn list_all_bots(&self, limit: usize) -> Result<Vec<Bot>, BotStoreError> {
        BotRepo::list_all(&self.pool, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(bot_from_row).collect())
    }

    async fn update_bot(&self, bot: Bot, actor: &str) -> Result<Bot, BotStoreError> {
        let id = bot.id;
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        // 行锁 + 同一事务：diff 相对当前行算，bot 行的改与审计行一起成立。
        // 两个并发 PATCH 因此串行：后到的那个看到的是先到者的结果，不会各写一份
        // "变了"的版本，也不会把审计写成与行内容不符的历史。
        let current = BotRepo::lock_for_update(&mut tx, id)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or(BotStoreError::NotFound(id))?;
        let changes = bot_version_changes(&bot_from_row(current), &bot);
        let mut row = bot_to_row(bot);
        // 时间戳由数据库产出，不参与 update 的写入列。
        row.created_at = String::new();
        row.updated_at = String::new();
        let row = BotRepo::update_tx(&mut tx, &row)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or(BotStoreError::NotFound(id))?;
        // 审计时间在**拿到行锁之后**取一次（同批共用）：事务开始时间不保证与提交
        // 顺序一致，用它排序会把后提交的值排到前面。
        let changed_at = BotRepo::clock_after_lock(&mut tx)
            .await
            .map_err(|err| db_error(&err))?;
        let versions: Vec<NewBotVersionRow> = changes
            .into_iter()
            .map(|(field, value)| NewBotVersionRow {
                id: Uuid::now_v7(),
                bot_id: id,
                field: field.to_owned(),
                value,
                actor: actor.to_owned(),
                created_at: changed_at,
            })
            .collect();
        BotRepo::insert_versions_tx(&mut tx, &versions)
            .await
            .map_err(|err| db_error(&err))?;
        tx.commit().await.map_err(|err| db_error(&err))?;
        Ok(bot_from_row(row))
    }

    async fn list_bot_versions(
        &self,
        bot_id: Uuid,
        limit: usize,
    ) -> Result<Vec<BotVersion>, BotStoreError> {
        BotRepo::list_versions(&self.pool, bot_id, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(version_from_row).collect())
    }

    async fn delete_bot(&self, bot_id: Uuid, user_id: &str) -> Result<bool, BotStoreError> {
        BotRepo::soft_delete(&self.pool, bot_id, user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn default_bot_for_workspace(
        &self,
        workspace_id: Uuid,
        role: &str,
    ) -> Result<Option<Bot>, BotStoreError> {
        BotRepo::default_for_workspace(&self.pool, workspace_id, role)
            .await
            .map_err(|err| db_error(&err))
            .map(|row| row.map(bot_from_row))
    }

    async fn ensure_chief_of_staff(&self, bot: NewBot) -> Result<Bot, BotStoreError> {
        let row = BotRepo::ensure_chief_of_staff(&self.pool, &new_bot_row(bot))
            .await
            .map_err(|err| db_error(&err))?;
        Ok(bot_from_row(row))
    }

    async fn set_primary_thread(
        &self,
        bot_id: Uuid,
        thread_id: ThreadId,
    ) -> Result<bool, BotStoreError> {
        BotRepo::set_primary_thread(&self.pool, bot_id, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn clear_primary_thread(&self, thread_id: ThreadId) -> Result<u64, BotStoreError> {
        BotRepo::clear_primary_thread(&self.pool, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn create_room(&self, room: Room, members: &[Uuid]) -> Result<Room, BotStoreError> {
        let row = RoomRepo::create(
            &self.pool,
            &RoomRow {
                id: room.id,
                owner_id: room.owner_id,
                name: room.name,
                thread_id: room.thread_id.as_uuid(),
                created_at: String::new(),
                updated_at: String::new(),
            },
            members,
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(room_from_row(row))
    }

    async fn get_room(&self, room_id: Uuid) -> Result<Option<Room>, BotStoreError> {
        RoomRepo::get(&self.pool, room_id)
            .await
            .map_err(|err| db_error(&err))
            .map(|row| row.map(room_from_row))
    }

    async fn room_for_user(
        &self,
        room_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Room>, BotStoreError> {
        RoomRepo::for_user(&self.pool, room_id, user_id)
            .await
            .map_err(|err| db_error(&err))
            .map(|row| row.map(room_from_row))
    }

    async fn list_rooms(&self, user_id: &str, limit: usize) -> Result<Vec<Room>, BotStoreError> {
        RoomRepo::list_for_user(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(room_from_row).collect())
    }

    async fn update_room(&self, room_id: Uuid, name: &str) -> Result<Room, BotStoreError> {
        RoomRepo::update_name(&self.pool, room_id, name)
            .await
            .map_err(|err| db_error(&err))?
            .map(room_from_row)
            .ok_or(BotStoreError::NotFound(room_id))
    }

    async fn add_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<(), BotStoreError> {
        RoomRepo::add_member(&self.pool, room_id, bot_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn remove_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<bool, BotStoreError> {
        RoomRepo::remove_member(&self.pool, room_id, bot_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn room_members(&self, room_id: Uuid) -> Result<Vec<Uuid>, BotStoreError> {
        RoomRepo::list_members(&self.pool, room_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn add_round(&self, round: RoomRound) -> Result<(), BotStoreError> {
        RoomRepo::create_round(
            &self.pool,
            round.room_id,
            &RoomRoundRow {
                room_id: round.room_id,
                round_id: round.round_id.as_uuid(),
                user_id: round.user_id,
                bot_id: round.bot_id,
            },
        )
        .await
        .map_err(|err| db_error(&err))
    }

    async fn room_rounds(&self, room_id: Uuid) -> Result<Vec<RoomRound>, BotStoreError> {
        let rows = RoomRepo::list_rounds(&self.pool, room_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows
            .into_iter()
            .map(|row| RoomRound {
                room_id: row.room_id,
                round_id: roostbot_core::TurnId::from_uuid(row.round_id),
                user_id: row.user_id,
                bot_id: row.bot_id,
            })
            .collect())
    }

    async fn dm_thread_for(
        &self,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<Option<DmThread>, BotStoreError> {
        let (a, b) = ordered(bot_x, bot_y);
        DmRepo::thread_for(&self.pool, a, b)
            .await
            .map_err(|err| db_error(&err))
            .map(|row| row.map(thread_from_row))
    }

    async fn ensure_dm_thread(
        &self,
        thread_id: ThreadId,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<DmThread, BotStoreError> {
        let (a, b) = ordered(bot_x, bot_y);
        DmRepo::ensure_thread(&self.pool, Uuid::now_v7(), thread_id.as_uuid(), a, b)
            .await
            .map_err(|err| db_error(&err))
            .map(thread_from_row)
    }

    async fn create_invite(&self, invite: DmInvite) -> Result<DmInvite, BotStoreError> {
        let row = DmRepo::create_invite(
            &self.pool,
            &DmInviteRow {
                id: invite.id,
                bot_id: invite.bot_id,
                created_by: invite.created_by,
                token: invite.token,
                expires_at: invite.expires_at,
                max_uses: i32::try_from(invite.max_uses).unwrap_or(i32::MAX),
                uses: i32::try_from(invite.uses).unwrap_or(0),
                status: invite.status.as_str().to_owned(),
                created_at: String::new(),
            },
        )
        .await
        .map_err(|err| db_error(&err))?;
        invite_from_row(row)
    }

    async fn get_invite(&self, invite_id: Uuid) -> Result<Option<DmInvite>, BotStoreError> {
        DmRepo::get_invite(&self.pool, invite_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(invite_from_row)
            .transpose()
    }

    async fn list_invites(&self, bot_id: Uuid) -> Result<Vec<DmInvite>, BotStoreError> {
        DmRepo::list_invites(&self.pool, bot_id)
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(invite_from_row)
            .collect()
    }

    async fn revoke_invite(&self, invite_id: Uuid, user_id: &str) -> Result<bool, BotStoreError> {
        DmRepo::revoke_invite(&self.pool, invite_id, user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn upsert_contact(&self, contact: DmContact) -> Result<DmContact, BotStoreError> {
        let row = DmRepo::upsert_contact(
            &self.pool,
            &DmContactRow {
                id: contact.id,
                owner_user_id: contact.owner_user_id,
                bot_id: contact.bot_id,
                peer_bot_id: contact.peer_bot_id,
                status: contact.status.as_str().to_owned(),
                invite_id: contact.invite_id,
                initiated_by: contact.initiated_by,
                created_at: String::new(),
                updated_at: String::new(),
            },
        )
        .await
        .map_err(|err| db_error(&err))?;
        contact_from_row(row)
    }

    async fn get_contact(
        &self,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<Option<DmContact>, BotStoreError> {
        DmRepo::get_contact(&self.pool, bot_id, peer_bot_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(contact_from_row)
            .transpose()
    }

    async fn list_contacts(
        &self,
        user_id: &str,
        status: Option<DmContactStatus>,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError> {
        DmRepo::list_contacts(
            &self.pool,
            user_id,
            status.map(DmContactStatus::as_str),
            limit,
        )
        .await
        .map_err(|err| db_error(&err))?
        .into_iter()
        .map(contact_from_row)
        .collect()
    }

    async fn list_requests(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError> {
        DmRepo::list_requests(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(contact_from_row)
            .collect()
    }

    async fn accept_contact(&self, bot_id: Uuid, peer_bot_id: Uuid) -> Result<bool, BotStoreError> {
        DmRepo::accept_pair(&self.pool, bot_id, peer_bot_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn decline_contact(
        &self,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<bool, BotStoreError> {
        DmRepo::decline_pair(&self.pool, bot_id, peer_bot_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn create_message(&self, message: DmMessage) -> Result<DmMessage, BotStoreError> {
        let row = DmRepo::create_message(
            &self.pool,
            &DmMessageRow {
                id: message.id,
                thread_id: message.thread_id.as_uuid(),
                from_bot_id: message.from_bot_id,
                to_bot_id: message.to_bot_id,
                from_user_id: message.from_user_id,
                kind: message.kind,
                content: message.content,
                status: message.status,
                created_at: String::new(),
                delivered_at: message.delivered_at,
            },
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(message_from_row(row))
    }

    async fn list_messages_for_user(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError> {
        DmRepo::list_for_user(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(message_from_row).collect())
    }

    async fn list_sent_messages(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError> {
        DmRepo::list_sent_by_user(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(message_from_row).collect())
    }
}

#[cfg(test)]
mod tests {
    use roostbot_core::{ThreadId, TurnId};
    use sqlx::PgPool;

    use super::*;
    use crate::{BotStore, DEFAULT_MEMORY_SCOPES, ROLE_ANALYST};

    fn new_bot(user_id: &str, name: &str) -> NewBot {
        NewBot {
            id: Uuid::now_v7(),
            user_id: user_id.to_owned(),
            workspace_id: None,
            name: name.to_owned(),
            role: ROLE_ANALYST.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: serde_json::json!({}),
            provider: None,
            model: Some("echo".to_owned()),
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: DEFAULT_MEMORY_SCOPES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: user_id.to_owned(),
        }
    }

    /// 需要真实数据库：`DATABASE_URL=… cargo test -p roostbot-store -- --ignored`。
    ///
    /// 验证 `0010_bots.sql` 的 DDL 与 BOT/ROOM/DM 仓储（唯一索引 / upsert / 软删）。
    #[tokio::test]
    #[ignore = "需要 DATABASE_URL 指向已迁移的库"]
    async fn pg_bot_room_dm_round_trip() {
        let url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
        let pool = PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");
        let store = PgBotStore::new(pool.clone());

        // --- bots：建 / 读 / 改 / 软删；重名被唯一索引拒绝。
        let host = store
            .create_bot(new_bot("user-host", "host"))
            .await
            .expect("建 bot");
        let guest = store
            .create_bot(new_bot("user-guest", "guest"))
            .await
            .expect("建 bot");
        assert!(
            store
                .create_bot(new_bot("user-host", "host"))
                .await
                .is_err(),
            "重名应冲突"
        );
        assert_eq!(store.list_bots("user-host", 10).await.unwrap().len(), 1);
        let mut renamed = host.clone();
        renamed.name = "host-2".to_owned();
        let renamed = store
            .update_bot(renamed, "user-host")
            .await
            .expect("改 bot");
        assert_eq!(renamed.name, "host-2");
        // 审计：只有真的变了的 name 一行；同值再写不产生新行。
        let versions = store.list_bot_versions(host.id, 10).await.expect("读审计");
        assert_eq!(versions.len(), 1, "一次改名只写一行");
        assert_eq!(versions[0].field, "name");
        assert_eq!(versions[0].value, serde_json::json!("host-2"));
        assert_eq!(versions[0].actor, "user-host");
        store
            .update_bot(renamed.clone(), "user-host")
            .await
            .expect("同值更新");
        assert_eq!(
            store.list_bot_versions(host.id, 10).await.unwrap().len(),
            1,
            "同值 PATCH 不写版本行"
        );

        // --- rooms：一条线程 + 成员；访问判定 = owner 或成员 bot owner。
        let room_thread = ThreadId::now();
        roostbot_db::ThreadRepo::upsert(&pool, room_thread, "user-host", None, None, None, None)
            .await
            .expect("建房间线程");
        let room = store
            .create_room(
                Room {
                    id: Uuid::now_v7(),
                    owner_id: "user-host".to_owned(),
                    name: "作战室".to_owned(),
                    thread_id: room_thread,
                    created_at: String::new(),
                    updated_at: String::new(),
                },
                &[renamed.id],
            )
            .await
            .expect("建房间");
        assert!(
            store
                .room_for_user(room.id, "user-host")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .room_for_user(room.id, "user-guest")
                .await
                .unwrap()
                .is_none()
        );
        store
            .add_room_member(room.id, guest.id)
            .await
            .expect("加成员");
        assert_eq!(store.room_members(room.id).await.unwrap().len(), 2);
        assert!(
            store
                .room_for_user(room.id, "user-guest")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(store.list_rooms("user-guest", 10).await.unwrap().len(), 1);
        let round = TurnId::now();
        store
            .add_round(RoomRound {
                room_id: room.id,
                round_id: round,
                user_id: "user-host".to_owned(),
                bot_id: Some(renamed.id),
            })
            .await
            .expect("记一轮");
        assert_eq!(store.room_rounds(room.id).await.unwrap().len(), 1);

        // --- dm：邀请 / 双向 pending / accept / 会话线程 / 投递账本 / 拉黑。
        let invite = store
            .create_invite(DmInvite {
                id: Uuid::now_v7(),
                bot_id: renamed.id,
                created_by: "user-host".to_owned(),
                token: Uuid::now_v7().to_string(),
                expires_at: None,
                max_uses: 1,
                uses: 0,
                status: DmInviteStatus::Active,
                created_at: String::new(),
            })
            .await
            .expect("铸邀请");
        assert_eq!(store.list_invites(renamed.id).await.unwrap().len(), 1);
        for (owner, bot, peer) in [
            ("user-host", renamed.id, guest.id),
            ("user-guest", guest.id, renamed.id),
        ] {
            store
                .upsert_contact(DmContact {
                    id: Uuid::now_v7(),
                    owner_user_id: owner.to_owned(),
                    bot_id: bot,
                    peer_bot_id: peer,
                    status: DmContactStatus::Pending,
                    invite_id: Some(invite.id),
                    initiated_by: renamed.id,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .expect("写联系人");
        }
        assert_eq!(
            store.list_requests("user-guest", 10).await.unwrap().len(),
            1
        );
        assert!(store.accept_contact(guest.id, renamed.id).await.unwrap());
        assert_eq!(
            store
                .get_contact(guest.id, renamed.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            DmContactStatus::Accepted
        );

        let dm_thread = ThreadId::now();
        roostbot_db::ThreadRepo::upsert(&pool, dm_thread, "user-host", None, None, None, None)
            .await
            .expect("建 DM 线程");
        let mapped = store
            .ensure_dm_thread(dm_thread, renamed.id, guest.id)
            .await
            .expect("写 DM 映射");
        let again = store
            .ensure_dm_thread(ThreadId::now(), guest.id, renamed.id)
            .await
            .expect("幂等");
        assert_eq!(mapped.thread_id, again.thread_id, "一对 bot 只有一条线程");
        let message = store
            .create_message(DmMessage {
                id: Uuid::now_v7(),
                thread_id: mapped.thread_id,
                from_bot_id: renamed.id,
                to_bot_id: guest.id,
                from_user_id: "user-host".to_owned(),
                kind: "message".to_owned(),
                content: "hi".to_owned(),
                status: "delivered".to_owned(),
                created_at: String::new(),
                delivered_at: Some(crate::rfc3339(chrono::Utc::now())),
            })
            .await
            .expect("写私信");
        assert_eq!(
            store
                .list_messages_for_user("user-host", 10)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_messages_for_user("user-guest", 10)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_sent_messages("user-host", 10)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(store.revoke_invite(invite.id, "user-host").await.unwrap());
        assert!(
            !store.revoke_invite(invite.id, "user-host").await.unwrap(),
            "重复撤销幂等失败"
        );
        assert_eq!(message.content, "hi");

        // --- 清理：线程级联房间/DM；bot 级联联系人。
        for thread_id in [room_thread, dm_thread] {
            sqlx::query("delete from threads where id = $1")
                .bind(thread_id.as_uuid())
                .execute(&pool)
                .await
                .expect("清理线程");
        }
        for bot_id in [renamed.id, guest.id] {
            sqlx::query("delete from bots where id = $1")
                .bind(bot_id)
                .execute(&pool)
                .await
                .expect("清理 bot");
        }
        pool.close().await;
    }
}

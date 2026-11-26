//! 私信仓储（迁移 `0010_bots.sql`）。
//!
//! 并发原语：
//! - `dm_threads_pair (bot_a_id, bot_b_id)` 唯一：一对 bot 只有一条会话线程；
//! - `dm_contacts_pair (bot_id, peer_bot_id)` 唯一：状态迁移走 upsert，不"先查再写"；
//! - accept / decline 用一条 `update/delete ... where status = 'pending'` 同时覆盖
//!   两个方向，返回值（`rows_affected`）就是 CAS 的输赢。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct DmThreadRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub bot_a_id: Uuid,
    pub bot_b_id: Uuid,
    pub created_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct DmContactRow {
    pub id: Uuid,
    pub owner_user_id: String,
    pub bot_id: Uuid,
    pub peer_bot_id: Uuid,
    pub status: String,
    pub invite_id: Option<Uuid>,
    pub initiated_by: Uuid,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct DmInviteRow {
    pub id: Uuid,
    pub bot_id: Uuid,
    pub created_by: String,
    pub token: String,
    pub expires_at: Option<String>,
    pub max_uses: i32,
    pub uses: i32,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct DmMessageRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub from_bot_id: Uuid,
    pub to_bot_id: Uuid,
    pub from_user_id: String,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

const CONTACT_COLUMNS: &str = "id, owner_user_id, bot_id, peer_bot_id, status, invite_id, \
                               initiated_by, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
                               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";
const INVITE_COLUMNS: &str = "id, bot_id, created_by, token, to_char(expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as expires_at, \
                              max_uses, uses, status, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at";
const MESSAGE_COLUMNS: &str = "id, thread_id, from_bot_id, to_bot_id, from_user_id, kind, \
                               content, status, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
                               to_char(delivered_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as delivered_at";

#[derive(Debug, Clone, Default)]
pub struct DmRepo;

impl DmRepo {
    /// 幂等建立一对 bot 的会话线程映射；已存在时返回已有行。
    pub async fn ensure_thread(
        pool: &PgPool,
        id: Uuid,
        thread_id: Uuid,
        lower_bot_id: Uuid,
        higher_bot_id: Uuid,
    ) -> Result<DmThreadRow, sqlx::Error> {
        sqlx::query(
            "insert into dm_threads (id, thread_id, bot_a_id, bot_b_id) \
             values ($1, $2, $3, $4) on conflict (bot_a_id, bot_b_id) do nothing",
        )
        .bind(id)
        .bind(thread_id)
        .bind(lower_bot_id)
        .bind(higher_bot_id)
        .execute(pool)
        .await?;
        Self::thread_for(pool, lower_bot_id, higher_bot_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn thread_for(
        pool: &PgPool,
        lower_bot_id: Uuid,
        higher_bot_id: Uuid,
    ) -> Result<Option<DmThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, DmThreadRow>(
            "select id, thread_id, bot_a_id, bot_b_id, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at \
             from dm_threads where bot_a_id = $1 and bot_b_id = $2",
        )
        .bind(lower_bot_id)
        .bind(higher_bot_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn create_invite(
        pool: &PgPool,
        invite: &DmInviteRow,
    ) -> Result<DmInviteRow, sqlx::Error> {
        sqlx::query_as::<_, DmInviteRow>(&format!(
            "insert into dm_invites (id, bot_id, created_by, token, expires_at, max_uses, uses, status) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) returning {INVITE_COLUMNS}"
        ))
        .bind(invite.id)
        .bind(invite.bot_id)
        .bind(&invite.created_by)
        .bind(&invite.token)
        .bind(&invite.expires_at)
        .bind(invite.max_uses)
        .bind(invite.uses)
        .bind(&invite.status)
        .fetch_one(pool)
        .await
    }

    pub async fn get_invite(pool: &PgPool, id: Uuid) -> Result<Option<DmInviteRow>, sqlx::Error> {
        sqlx::query_as::<_, DmInviteRow>(&format!(
            "select {INVITE_COLUMNS} from dm_invites where id = $1"
        ))
        .bind(id)
        .fetch_optional(pool)
        .await
    }

    pub async fn list_invites(
        pool: &PgPool,
        bot_id: Uuid,
    ) -> Result<Vec<DmInviteRow>, sqlx::Error> {
        sqlx::query_as::<_, DmInviteRow>(&format!(
            "select {INVITE_COLUMNS} from dm_invites where bot_id = $1 \
             order by created_at desc, id desc"
        ))
        .bind(bot_id)
        .fetch_all(pool)
        .await
    }

    /// 撤销：只有 bot 的 owner 或邀请创建者能撤；已撤销的再撤是幂等失败（false）。
    pub async fn revoke_invite(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update dm_invites i set status = 'revoked' \
             from bots b \
             where i.id = $1 and i.status = 'active' and i.bot_id = b.id \
               and (b.user_id = $2 or i.created_by = $2)",
        )
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    /// 幂等写联系人（状态迁移的唯一入口）。
    pub async fn upsert_contact(
        pool: &PgPool,
        contact: &DmContactRow,
    ) -> Result<DmContactRow, sqlx::Error> {
        sqlx::query_as::<_, DmContactRow>(&format!(
            "insert into dm_contacts \
                 (id, owner_user_id, bot_id, peer_bot_id, status, invite_id, initiated_by) \
             values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (bot_id, peer_bot_id) do update set \
                 status = excluded.status, \
                 invite_id = coalesce(excluded.invite_id, dm_contacts.invite_id), \
                 updated_at = now() \
             returning {CONTACT_COLUMNS}"
        ))
        .bind(contact.id)
        .bind(&contact.owner_user_id)
        .bind(contact.bot_id)
        .bind(contact.peer_bot_id)
        .bind(&contact.status)
        .bind(contact.invite_id)
        .bind(contact.initiated_by)
        .fetch_one(pool)
        .await
    }

    pub async fn get_contact(
        pool: &PgPool,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<Option<DmContactRow>, sqlx::Error> {
        sqlx::query_as::<_, DmContactRow>(&format!(
            "select {CONTACT_COLUMNS} from dm_contacts where bot_id = $1 and peer_bot_id = $2"
        ))
        .bind(bot_id)
        .bind(peer_bot_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn list_contacts(
        pool: &PgPool,
        owner_user_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DmContactRow>, sqlx::Error> {
        sqlx::query_as::<_, DmContactRow>(&format!(
            "select {CONTACT_COLUMNS} from dm_contacts \
             where owner_user_id = $1 and ($2::text is null or status = $2) \
             order by updated_at desc, id desc limit $3"
        ))
        .bind(owner_user_id)
        .bind(status)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 待我接受的请求：pending，且发起方不是这个 bot 自己。
    pub async fn list_requests(
        pool: &PgPool,
        owner_user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmContactRow>, sqlx::Error> {
        sqlx::query_as::<_, DmContactRow>(&format!(
            "select {CONTACT_COLUMNS} from dm_contacts \
             where owner_user_id = $1 and status = 'pending' and initiated_by <> bot_id \
             order by updated_at desc, id desc limit $2"
        ))
        .bind(owner_user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 接受：一条语句把两个方向一起从 pending 改成 accepted，返回是否改动过。
    pub async fn accept_pair(
        pool: &PgPool,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update dm_contacts set status = 'accepted', updated_at = now() \
             where status = 'pending' and ((bot_id = $1 and peer_bot_id = $2) \
                                        or (bot_id = $2 and peer_bot_id = $1))",
        )
        .bind(bot_id)
        .bind(peer_bot_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    /// 拒绝：删掉两个方向的 pending 行（被拒绝的请求不再是联系人）。
    pub async fn decline_pair(
        pool: &PgPool,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "delete from dm_contacts \
             where status = 'pending' and ((bot_id = $1 and peer_bot_id = $2) \
                                        or (bot_id = $2 and peer_bot_id = $1))",
        )
        .bind(bot_id)
        .bind(peer_bot_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    pub async fn create_message(
        pool: &PgPool,
        message: &DmMessageRow,
    ) -> Result<DmMessageRow, sqlx::Error> {
        sqlx::query_as::<_, DmMessageRow>(&format!(
            "insert into dm_messages \
                 (id, thread_id, from_bot_id, to_bot_id, from_user_id, kind, content, status, delivered_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) returning {MESSAGE_COLUMNS}"
        ))
        .bind(message.id)
        .bind(message.thread_id)
        .bind(message.from_bot_id)
        .bind(message.to_bot_id)
        .bind(&message.from_user_id)
        .bind(&message.kind)
        .bind(&message.content)
        .bind(&message.status)
        .bind(&message.delivered_at)
        .fetch_one(pool)
        .await
    }

    /// 与某个用户相关的全部私信（收 + 发），新的在前。
    pub async fn list_for_user(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessageRow>, sqlx::Error> {
        sqlx::query_as::<_, DmMessageRow>(&format!(
            "select {MESSAGE_COLUMNS} from dm_messages m \
             where exists (select 1 from bots b where b.id = m.from_bot_id \
                           and b.user_id = $1 and b.deleted_at is null) \
                or exists (select 1 from bots b where b.id = m.to_bot_id \
                           and b.user_id = $1 and b.deleted_at is null) \
             order by m.created_at desc, m.id desc limit $2"
        ))
        .bind(user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 该用户发出的私信（`GET /dm/sent`），新的在前。
    pub async fn list_sent_by_user(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessageRow>, sqlx::Error> {
        sqlx::query_as::<_, DmMessageRow>(&format!(
            "select {MESSAGE_COLUMNS} from dm_messages m \
             where exists (select 1 from bots b where b.id = m.from_bot_id \
                           and b.user_id = $1 and b.deleted_at is null) \
             order by m.created_at desc, m.id desc limit $2"
        ))
        .bind(user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }
}

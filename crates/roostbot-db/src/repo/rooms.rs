//! 房间仓储（迁移 `0010_bots.sql`）。
//!
//! 并发原语：
//! - `rooms.thread_id` 唯一：一个房间只对应一条会话线程；
//! - `room_members` 主键 `(room_id, bot_id)`：重复加人是幂等的（`on conflict do nothing`）；
//! - 访问判定（owner 或"拥有在房间里的 bot"）只写在 SQL 里（[`RoomRepo::for_user`]），
//!   API 不自己拼两段查询。
//!
//! 房间消息正文不在这张表：`room_rounds` 只补 sender 投影元数据，正文仍在 `items`。

use roostbot_core::TurnId;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct RoomRow {
    pub id: Uuid,
    pub owner_id: String,
    pub name: String,
    pub thread_id: Uuid,
    /// RFC 3339（SQL 里 `::text`）。
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct RoomRoundRow {
    pub room_id: Uuid,
    pub round_id: Uuid,
    pub user_id: String,
    pub bot_id: Option<Uuid>,
}

const ROOM_COLUMNS: &str = "r.id, r.owner_id, r.name, r.thread_id, \
                            to_char(r.created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, to_char(r.updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, Clone, Default)]
pub struct RoomRepo;

impl RoomRepo {
    /// 建房间 + 一次写入初始成员（同一事务：要么都成功，要么都不落）。
    pub async fn create(
        pool: &PgPool,
        room: &RoomRow,
        members: &[Uuid],
    ) -> Result<RoomRow, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query_as::<_, RoomRow>(
            "insert into rooms (id, owner_id, name, thread_id) values ($1, $2, $3, $4) \
             returning id, owner_id, name, thread_id, \
                       to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at",
        )
        .bind(room.id)
        .bind(&room.owner_id)
        .bind(&room.name)
        .bind(room.thread_id)
        .fetch_one(&mut *tx)
        .await?;
        for bot_id in members {
            sqlx::query(
                "insert into room_members (room_id, bot_id) values ($1, $2) \
                 on conflict (room_id, bot_id) do nothing",
            )
            .bind(room.id)
            .bind(bot_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Self::get(pool, room.id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn get(pool: &PgPool, room_id: Uuid) -> Result<Option<RoomRow>, sqlx::Error> {
        sqlx::query_as::<_, RoomRow>(&format!(
            "select {ROOM_COLUMNS} from rooms r where r.id = $1"
        ))
        .bind(room_id)
        .fetch_optional(pool)
        .await
    }

    /// 访问判定：owner 本人，或拥有房间里任一活 bot。
    ///
    /// 不区分"不存在"与"无权"是**调用方**的事（404 vs 403 由接口层决定），
    /// 这里只回答"这个用户能不能访问这条记录"。
    pub async fn for_user(
        pool: &PgPool,
        room_id: Uuid,
        user_id: &str,
    ) -> Result<Option<RoomRow>, sqlx::Error> {
        sqlx::query_as::<_, RoomRow>(&format!(
            "select {ROOM_COLUMNS} from rooms r \
             where r.id = $1 and (r.owner_id = $2 or exists ( \
                 select 1 from room_members m join bots b on b.id = m.bot_id \
                 where m.room_id = r.id and b.user_id = $2 and b.deleted_at is null))"
        ))
        .bind(room_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn list_for_user(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<RoomRow>, sqlx::Error> {
        sqlx::query_as::<_, RoomRow>(&format!(
            "select distinct {ROOM_COLUMNS} from rooms r \
             left join room_members m on m.room_id = r.id \
             left join bots b on b.id = m.bot_id and b.deleted_at is null \
             where r.owner_id = $1 or b.user_id = $1 \
             order by updated_at desc, id desc limit $2"
        ))
        .bind(user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 改名；返回 `None` 表示房间不存在（owner 校验在调用方）。
    pub async fn update_name(
        pool: &PgPool,
        room_id: Uuid,
        name: &str,
    ) -> Result<Option<RoomRow>, sqlx::Error> {
        sqlx::query_as::<_, RoomRow>(
            "update rooms r set name = $2, updated_at = now() where r.id = $1 \
             returning r.id, r.owner_id, r.name, r.thread_id, \
                       to_char(r.created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, to_char(r.updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at",
        )
        .bind(room_id)
        .bind(name)
        .fetch_optional(pool)
        .await
    }

    /// 幂等加人；调用方已确认 bot 存在。
    pub async fn add_member(pool: &PgPool, room_id: Uuid, bot_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into room_members (room_id, bot_id) values ($1, $2) \
             on conflict (room_id, bot_id) do nothing",
        )
        .bind(room_id)
        .bind(bot_id)
        .execute(pool)
        .await?;
        // 成员变化也算房间更新（侧边栏按 updated_at 排序）。
        sqlx::query("update rooms set updated_at = now() where id = $1")
            .bind(room_id)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub async fn remove_member(
        pool: &PgPool,
        room_id: Uuid,
        bot_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query("delete from room_members where room_id = $1 and bot_id = $2")
            .bind(room_id)
            .bind(bot_id)
            .execute(pool)
            .await?
            .rows_affected();
        if rows > 0 {
            sqlx::query("update rooms set updated_at = now() where id = $1")
                .bind(room_id)
                .execute(pool)
                .await?;
        }
        Ok(rows > 0)
    }

    /// 成员按加入顺序返回（第一个成员默认是回答者）。
    pub async fn list_members(pool: &PgPool, room_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
        let rows: Vec<(Uuid,)> = sqlx::query_as(
            "select bot_id from room_members where room_id = $1 order by added_at, bot_id",
        )
        .bind(room_id)
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().map(|(bot_id,)| bot_id).collect())
    }

    pub async fn create_round(
        pool: &PgPool,
        room_id: Uuid,
        round: &RoomRoundRow,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into room_rounds (room_id, round_id, user_id, bot_id) \
             values ($1, $2, $3, $4) on conflict (room_id, round_id) do nothing",
        )
        .bind(room_id)
        .bind(round.round_id)
        .bind(&round.user_id)
        .bind(round.bot_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn list_rounds(
        pool: &PgPool,
        room_id: Uuid,
    ) -> Result<Vec<RoomRoundRow>, sqlx::Error> {
        sqlx::query_as::<_, RoomRoundRow>(
            "select room_id, round_id, user_id, bot_id from room_rounds \
             where room_id = $1 order by created_at, round_id",
        )
        .bind(room_id)
        .fetch_all(pool)
        .await
    }

    /// 轮次 id 在领域里就是 turn id。
    #[must_use]
    pub const fn round_turn(round: &RoomRoundRow) -> TurnId {
        TurnId::from_uuid(round.round_id)
    }
}

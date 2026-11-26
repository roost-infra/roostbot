//! bot 仓储（迁移 `0010_bots.sql`）。
//!
//! 并发原语：
//! - `bots_name_per_user` 部分唯一索引（`deleted_at is null`）保证同一用户的活 bot
//!   名字唯一；重复创建由数据库拒绝（23505 → 由 store 翻成 Conflict）；
//! - 删除是**软删**（`deleted_at = now()`），读接口一律带 `deleted_at is null`，
//!   行保留可审计；名字因此可以在软删后复用。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct BotRow {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub role: String,
    pub runtime: String,
    pub model: Option<String>,
    /// RFC 3339（SQL 里 `::text`）。
    pub created_at: String,
    pub updated_at: String,
}

const BOT_COLUMNS: &str = "id, user_id, name, role, runtime, model, \
                           to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
                           to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, Clone, Default)]
pub struct BotRepo;

impl BotRepo {
    pub async fn create(pool: &PgPool, bot: &BotRow) -> Result<BotRow, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "insert into bots (id, user_id, name, role, runtime, model) \
             values ($1, $2, $3, $4, $5, $6) returning {BOT_COLUMNS}"
        ))
        .bind(bot.id)
        .bind(&bot.user_id)
        .bind(&bot.name)
        .bind(&bot.role)
        .bind(&bot.runtime)
        .bind(&bot.model)
        .fetch_one(pool)
        .await
    }

    pub async fn get(pool: &PgPool, bot_id: Uuid) -> Result<Option<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "select {BOT_COLUMNS} from bots where id = $1 and deleted_at is null"
        ))
        .bind(bot_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn list_by_user(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "select {BOT_COLUMNS} from bots where user_id = $1 and deleted_at is null \
             order by created_at desc, id desc limit $2"
        ))
        .bind(user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 整体覆写可编辑字段；不存在或已软删时返回 `None`。
    pub async fn update(pool: &PgPool, bot: &BotRow) -> Result<Option<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "update bots set name = $2, role = $3, runtime = $4, model = $5, \
                 updated_at = now() \
             where id = $1 and deleted_at is null returning {BOT_COLUMNS}"
        ))
        .bind(bot.id)
        .bind(&bot.name)
        .bind(&bot.role)
        .bind(&bot.runtime)
        .bind(&bot.model)
        .fetch_optional(pool)
        .await
    }

    /// 软删：只有 owner 能删；返回是否真的改了一行。
    pub async fn soft_delete(
        pool: &PgPool,
        bot_id: Uuid,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update bots set deleted_at = now(), updated_at = now() \
             where id = $1 and user_id = $2 and deleted_at is null",
        )
        .bind(bot_id)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }
}

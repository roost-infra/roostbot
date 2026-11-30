//! bot 仓储（迁移 `0010_bots.sql` + `0021_bot_identity.sql` + `0057_bot_versions.sql`）。
//!
//! 并发原语：
//! - `bots_name_per_user` 部分唯一索引（`deleted_at is null and role = 'analyst'`）
//!   保证同一用户的**用户命名** bot 名字唯一；CoS 由服务端命名，独占自己的命名空间；
//! - `bots_one_chief_of_staff` 部分唯一索引（`role = 'chief_of_staff' and deleted_at is null`）
//!   保证一个用户只有一个活的 CoS，也是 `ensure_chief_of_staff` 的 `on conflict` 目标；
//! - 删除是**软删**（`deleted_at = now()`），读接口一律带 `deleted_at is null`，
//!   行保留可审计；名字因此可以在软删后复用。
//!
//! JSONB 列（avatar / skills / tools_allow / tools_deny / memory_scopes）在这一层
//! 用 `serde_json::Value` 透传：校验与默认值在领域层（`roostbot-store`）做，
//! 仓储不猜语义。
//!
//! 编辑审计（`bot_versions`）：`update_tx` 与 `insert_versions_tx` 必须由**同一个**
//! 事务调用——先 `lock_for_update` 读到当前行，调用方 diff 出真实变化的字段，再
//! update + 写行；拆开就可能在并发 PATCH 下写出与行内容不符的审计。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct BotRow {
    pub id: Uuid,
    pub user_id: String,
    /// 归属的工作区（Home 的 bot 也有归属）。存量行为 `NULL`（见迁移 0021）。
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub role: String,
    pub runtime: String,
    pub persona: String,
    pub avatar: serde_json::Value,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub skills: serde_json::Value,
    pub tools_allow: serde_json::Value,
    pub tools_deny: serde_json::Value,
    /// `ask` / `edits` / `auto` / `full`（数据库 check 保证取值）。
    pub approval: String,
    pub memory_scopes: serde_json::Value,
    /// `active` / `paused`（数据库 check 保证取值）。
    pub status: String,
    pub primary_thread_id: Option<Uuid>,
    pub created_by: String,
    /// RFC 3339（SQL 里 `::text`）。
    pub created_at: String,
    pub updated_at: String,
}

const BOT_COLUMNS: &str = "id, user_id, workspace_id, name, role, runtime, persona, avatar, \
                           provider, model, skills, tools_allow, tools_deny, approval, \
                           memory_scopes, status, primary_thread_id, created_by, \
                           to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
                           to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

/// 一次 bot 身份字段变更的审计行（迁移 `0057_bot_versions.sql`）。
#[derive(Debug, Clone, FromRow)]
pub struct BotVersionRow {
    pub id: Uuid,
    pub bot_id: Uuid,
    /// 变化的字段名（`persona` / `model` / `approval` …）。
    pub field: String,
    /// 该字段的新值：文本/枚举是 JSON 字符串，jsonb 列原样，清空可空列是 JSON null。
    pub value: serde_json::Value,
    /// 谁改的：用户 `user_id` / `system`。
    pub actor: String,
    /// RFC 3339（SQL 里 `::text`）。
    pub created_at: String,
}

/// 待写入的一条审计行；`id` 由调用方生成，`created_at` 是取得行锁后读到的时间
/// （同一次修改的多行共用这一个值，见 [`BotRepo::clock_after_lock`]）。
#[derive(Debug, Clone)]
pub struct NewBotVersionRow {
    pub id: Uuid,
    pub bot_id: Uuid,
    pub field: String,
    pub value: serde_json::Value,
    pub actor: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

const BOT_VERSION_COLUMNS: &str = "id, bot_id, field, value, actor, \
    to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at";

/// 可编辑字段的 SQL 片段（create 与 update 共用一份，避免两处漂移）。
const BOT_WRITE_COLUMNS: &str = "id, user_id, workspace_id, name, role, runtime, persona, avatar, \
                                 provider, model, skills, tools_allow, tools_deny, approval, \
                                 memory_scopes, status, primary_thread_id, created_by";

#[derive(Debug, Clone, Default)]
pub struct BotRepo;

impl BotRepo {
    pub async fn create(pool: &PgPool, bot: &BotRow) -> Result<BotRow, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "insert into bots ({BOT_WRITE_COLUMNS}) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) \
             returning {BOT_COLUMNS}"
        ))
        .bind(bot.id)
        .bind(&bot.user_id)
        .bind(bot.workspace_id)
        .bind(&bot.name)
        .bind(&bot.role)
        .bind(&bot.runtime)
        .bind(&bot.persona)
        .bind(&bot.avatar)
        .bind(&bot.provider)
        .bind(&bot.model)
        .bind(&bot.skills)
        .bind(&bot.tools_allow)
        .bind(&bot.tools_deny)
        .bind(&bot.approval)
        .bind(&bot.memory_scopes)
        .bind(&bot.status)
        .bind(bot.primary_thread_id)
        .bind(&bot.created_by)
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

    /// 跨用户列出活 bot（按 `created_at, id`）。只给一次性数据修复用。
    pub async fn list_all(pool: &PgPool, limit: usize) -> Result<Vec<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "select {BOT_COLUMNS} from bots where deleted_at is null \
             order by created_at, id limit $1"
        ))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 一个工作区的默认 bot（`role` 通常是 `analyst`）：最老的那个是默认。
    ///
    /// `order by created_at, id` 而不是不带序的 `limit 1`：默认身份必须**确定**，
    /// 否则同一工作区的两个回合可能跑在不同的 bot 上。
    pub async fn default_for_workspace(
        pool: &PgPool,
        workspace_id: Uuid,
        role: &str,
    ) -> Result<Option<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "select {BOT_COLUMNS} from bots \
             where workspace_id = $1 and role = $2 and deleted_at is null \
             order by created_at, id limit 1"
        ))
        .bind(workspace_id)
        .bind(role)
        .fetch_optional(pool)
        .await
    }

    /// 用户的 Chief of Staff：有就取，没有就建。
    ///
    /// `on conflict (user_id) where role = 'chief_of_staff' and deleted_at is null`
    /// 命中部分唯一索引 `bots_one_chief_of_staff`：并发懒创建由数据库收敛成一行，
    /// 输的那一方走后面的 `select` 拿到赢家的行。
    pub async fn ensure_chief_of_staff(pool: &PgPool, bot: &BotRow) -> Result<BotRow, sqlx::Error> {
        let inserted = sqlx::query_as::<_, BotRow>(&format!(
            "insert into bots ({BOT_WRITE_COLUMNS}) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) \
             on conflict (user_id) where role = 'chief_of_staff' and deleted_at is null do nothing \
             returning {BOT_COLUMNS}"
        ))
        .bind(bot.id)
        .bind(&bot.user_id)
        .bind(bot.workspace_id)
        .bind(&bot.name)
        .bind(&bot.role)
        .bind(&bot.runtime)
        .bind(&bot.persona)
        .bind(&bot.avatar)
        .bind(&bot.provider)
        .bind(&bot.model)
        .bind(&bot.skills)
        .bind(&bot.tools_allow)
        .bind(&bot.tools_deny)
        .bind(&bot.approval)
        .bind(&bot.memory_scopes)
        .bind(&bot.status)
        .bind(bot.primary_thread_id)
        .bind(&bot.created_by)
        .fetch_optional(pool)
        .await?;
        if let Some(row) = inserted {
            return Ok(row);
        }
        sqlx::query_as::<_, BotRow>(&format!(
            "select {BOT_COLUMNS} from bots \
             where user_id = $1 and role = 'chief_of_staff' and deleted_at is null \
             order by created_at, id limit 1"
        ))
        .bind(&bot.user_id)
        .fetch_one(pool)
        .await
    }

    /// 事务内读当前行并加行锁：审计 diff 必须对**当前**值算，不能对调用方早先
    /// 读到的快照算——否则并发 PATCH 会各写一份"变了"的审计。
    ///
    /// `for update` 与 [`Self::update_tx`] 同一个事务；行不存在 / 已软删返回 `None`。
    pub async fn lock_for_update(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        bot_id: Uuid,
    ) -> Result<Option<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "select {BOT_COLUMNS} from bots where id = $1 and deleted_at is null for update"
        ))
        .bind(bot_id)
        .fetch_optional(&mut **tx)
        .await
    }

    /// 在调用方的事务里整体覆写可编辑字段；不存在或已软删时返回 `None`。
    ///
    /// 与 [`Self::insert_versions_tx`] 必须同事务：行的改与审计的写一起成立。
    pub async fn update_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        bot: &BotRow,
    ) -> Result<Option<BotRow>, sqlx::Error> {
        sqlx::query_as::<_, BotRow>(&format!(
            "update bots set name = $2, role = $3, runtime = $4, persona = $5, avatar = $6, \
                 provider = $7, model = $8, skills = $9, tools_allow = $10, tools_deny = $11, \
                 approval = $12, memory_scopes = $13, status = $14, primary_thread_id = $15, \
                 updated_at = now() \
             where id = $1 and deleted_at is null returning {BOT_COLUMNS}"
        ))
        .bind(bot.id)
        .bind(&bot.name)
        .bind(&bot.role)
        .bind(&bot.runtime)
        .bind(&bot.persona)
        .bind(&bot.avatar)
        .bind(&bot.provider)
        .bind(&bot.model)
        .bind(&bot.skills)
        .bind(&bot.tools_allow)
        .bind(&bot.tools_deny)
        .bind(&bot.approval)
        .bind(&bot.memory_scopes)
        .bind(&bot.status)
        .bind(bot.primary_thread_id)
        .fetch_optional(&mut **tx)
        .await
    }

    /// 在调用方的事务里写审计行；空切片是 no-op（同值 PATCH 不写）。
    ///
    /// 逐行 insert 而不是多值拼 SQL：一次更新最多 14 行，可读性优先。
    /// `created_at` 由调用方显式传入（取得行锁之后的 `clock_timestamp()`，见
    /// [`Self::clock_after_lock`]），不用事务时间 `now()`：并发 PATCH 的事务开始
    /// 顺序与提交顺序可能相反，事务时间会把审计排成错误的历史顺序。
    pub async fn insert_versions_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        versions: &[NewBotVersionRow],
    ) -> Result<(), sqlx::Error> {
        for version in versions {
            sqlx::query(
                "insert into bot_versions (id, bot_id, field, value, actor, created_at) \
                 values ($1, $2, $3, $4, $5, $6)",
            )
            .bind(version.id)
            .bind(version.bot_id)
            .bind(&version.field)
            .bind(&version.value)
            .bind(&version.actor)
            .bind(version.created_at)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    /// 事务内读**当前**时钟（`clock_timestamp()`，不是事务开始时的 `now()`）。
    ///
    /// 审计时间必须在 [`Self::lock_for_update`] **之后**取：行锁决定提交顺序，
    /// 事务开始时间不保证这个顺序。
    pub async fn clock_after_lock(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<chrono::DateTime<chrono::Utc>, sqlx::Error> {
        sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut **tx)
            .await
    }

    /// 某 bot 的编辑审计，新的在前（`created_at, id` 都进排序，结果确定）。
    ///
    /// bot 软删后行仍在（审计保留）；调用方自己决定 bot 不可读时要不要追问版本。
    /// `order by` 里的 `created_at` 必须用**表限定名**：`BOT_VERSION_COLUMNS` 把
    /// `to_char(...)` 也起名为 `created_at`，不带限定会排到格式化文本（用不上索引）。
    pub async fn list_versions(
        pool: &PgPool,
        bot_id: Uuid,
        limit: usize,
    ) -> Result<Vec<BotVersionRow>, sqlx::Error> {
        sqlx::query_as::<_, BotVersionRow>(&format!(
            "select {BOT_VERSION_COLUMNS} from bot_versions where bot_id = $1 \
             order by bot_versions.created_at desc, bot_versions.id desc limit $2"
        ))
        .bind(bot_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 软删：只有 owner 能删；返回是否真的改了一行。
    ///
    /// 同时把 `status` 收成 `paused`：软删的 bot 不能以任何方式"还在回答"。
    pub async fn soft_delete(
        pool: &PgPool,
        bot_id: Uuid,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update bots set deleted_at = now(), status = 'paused', updated_at = now() \
             where id = $1 and user_id = $2 and deleted_at is null",
        )
        .bind(bot_id)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    /// 主会话线程（批次 6d）：**只在为空时写**，返回是否由本次写入。
    ///
    /// `primary_thread_id is null` 是 CAS 条件：同一 bot 并发开两条线程时
    /// 只有一个能拿到主会话，另一个的写入是 no-op（不会来回改主会话）。
    pub async fn set_primary_thread(
        pool: &PgPool,
        bot_id: Uuid,
        thread_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update bots set primary_thread_id = $2, updated_at = now() \
             where id = $1 and deleted_at is null and primary_thread_id is null",
        )
        .bind(bot_id)
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    /// 线程被删时清空"指向它"的主会话，返回清掉的行数。
    ///
    /// 线程删除是**软删**（`threads.deleted_at`），数据库外键的
    /// `on delete set null` 不会触发，所以必须显式 update——否则
    /// `primary_thread_id` 会一直指向一条已删线程。
    pub async fn clear_primary_thread(pool: &PgPool, thread_id: Uuid) -> Result<u64, sqlx::Error> {
        let rows = sqlx::query(
            "update bots set primary_thread_id = null, updated_at = now() \
             where primary_thread_id = $1",
        )
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows)
    }
}

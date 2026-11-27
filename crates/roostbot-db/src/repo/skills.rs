//! 技能仓储。
//!
//! 并发原语（见 `0013_memory_skills.sql` / `0031_skill_files.sql`）：
//! - `skills_user_scope_name` / `skills_workspace_scope_name` 两条**部分唯一索引**
//!   让"同名（大小写不敏感）"由数据库拒绝，不靠应用层先查再写；`command` 同理。
//! - 作用域用 `workspace_id is not distinct from $n` 表达，`NULL`（用户级）与
//!   `Some(uuid)`（工作区级）走同一套 SQL；
//! - 更新是整行替换（`where id = $1`），最后写入者胜——技能内容没有并发合并语义。
//!
//! 批次 12c 的 provenance（`0023_plugin_provenance.sql`）：`source_plugin` 记录
//! 这行是哪个插件 fan-out 出来的（NULL = 用户自己建的），`enabled` 供插件级启停
//! 使用——停用不删行（否则用户的分支笔记 / 改名都会丢），只从投影里隐藏。
//!
//! T7a 的文件树（`files jsonb` / `entry_path` / `content_hash` / `file_count`）与
//! 斜杠命令（`command`）、工具白名单（`allowed_tools`）、确认位（`confirmed`）
//! 都放在同一行：技能是**一条行**，多文件是这条行的属性，不是第二张表。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct SkillRow {
    pub id: Uuid,
    pub user_id: String,
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    /// path → text（jsonb 对象）。旧行由迁移回填一条 `entry_path`。
    pub files: serde_json::Value,
    pub entry_path: String,
    pub content_hash: String,
    pub file_count: i32,
    pub command: Option<String>,
    pub allowed_tools: serde_json::Value,
    pub confirmed: bool,
    pub source_plugin: Option<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, user_id, workspace_id, name, description, content, files, entry_path, \
                       content_hash, file_count, command, allowed_tools, confirmed, source_plugin, \
                       enabled, created_at, updated_at";

/// 一次写入的全部内容列（insert 与 replace 共用，避免两处列顺序漂移）。
pub struct SkillWrite<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub content: &'a str,
    pub files: &'a serde_json::Value,
    pub entry_path: &'a str,
    pub content_hash: &'a str,
    pub file_count: i32,
    pub command: Option<&'a str>,
    pub allowed_tools: &'a serde_json::Value,
    pub confirmed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SkillRepo;

impl SkillRepo {
    pub async fn list(
        pool: &PgPool,
        user_id: &str,
        workspace_id: Option<Uuid>,
    ) -> Result<Vec<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "select {COLUMNS} from skills \
             where user_id = $1 and workspace_id is not distinct from $2 \
             order by lower(name)"
        ))
        .bind(user_id)
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    pub async fn get(
        pool: &PgPool,
        user_id: &str,
        workspace_id: Option<Uuid>,
        name: &str,
    ) -> Result<Option<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "select {COLUMNS} from skills \
             where user_id = $1 and workspace_id is not distinct from $2 \
               and lower(name) = lower($3)"
        ))
        .bind(user_id)
        .bind(workspace_id)
        .bind(name)
        .fetch_optional(pool)
        .await
    }

    /// 插入失败若是唯一冲突（`23505`，名字或命令别名），调用方翻成 409。
    pub async fn insert(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        workspace_id: Option<Uuid>,
        source_plugin: Option<&str>,
        write: &SkillWrite<'_>,
    ) -> Result<SkillRow, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "insert into skills \
             (id, user_id, workspace_id, name, description, content, files, entry_path, \
              content_hash, file_count, command, allowed_tools, confirmed, source_plugin) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
             returning {COLUMNS}"
        ))
        .bind(id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(write.name)
        .bind(write.description)
        .bind(write.content)
        .bind(write.files)
        .bind(write.entry_path)
        .bind(write.content_hash)
        .bind(write.file_count)
        .bind(write.command)
        .bind(write.allowed_tools)
        .bind(write.confirmed)
        .bind(source_plugin)
        .fetch_one(pool)
        .await
    }

    /// 整行替换（内容列）。`None` = 该 id 不存在（调用方翻成 404）。
    ///
    /// **不动 provenance**：用户改技能内容不该把"这是插件装的"抹掉。
    /// `enabled` 走 [`Self::set_enabled`]，两件事分开写，避免一次 PATCH 语义过载。
    pub async fn replace(
        pool: &PgPool,
        id: Uuid,
        write: &SkillWrite<'_>,
    ) -> Result<Option<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "update skills set name = $2, description = $3, content = $4, files = $5, \
             entry_path = $6, content_hash = $7, file_count = $8, command = $9, \
             allowed_tools = $10, confirmed = $11, updated_at = now() \
             where id = $1 returning {COLUMNS}"
        ))
        .bind(id)
        .bind(write.name)
        .bind(write.description)
        .bind(write.content)
        .bind(write.files)
        .bind(write.entry_path)
        .bind(write.content_hash)
        .bind(write.file_count)
        .bind(write.command)
        .bind(write.allowed_tools)
        .bind(write.confirmed)
        .fetch_optional(pool)
        .await
    }

    /// 启停（不碰内容）。
    pub async fn set_enabled(
        pool: &PgPool,
        id: Uuid,
        enabled: bool,
    ) -> Result<Option<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "update skills set enabled = $2, updated_at = now() \
             where id = $1 returning {COLUMNS}"
        ))
        .bind(id)
        .bind(enabled)
        .fetch_optional(pool)
        .await
    }

    /// 改名 / 换作用域。唯一冲突由索引抛出（调用方翻 409）。
    pub async fn move_scope(
        pool: &PgPool,
        user_id: &str,
        from: Option<Uuid>,
        name: &str,
        to: Option<Uuid>,
        new_name: Option<&str>,
    ) -> Result<Option<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "update skills set workspace_id = $4, name = coalesce($5, name), updated_at = now() \
             where user_id = $1 and workspace_id is not distinct from $2 \
               and lower(name) = lower($3) returning {COLUMNS}"
        ))
        .bind(user_id)
        .bind(from)
        .bind(name)
        .bind(to)
        .bind(new_name)
        .fetch_optional(pool)
        .await
    }

    /// 返回受影响行数（0 = 本来就不存在）。
    pub async fn delete(
        pool: &PgPool,
        user_id: &str,
        workspace_id: Option<Uuid>,
        name: &str,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "delete from skills \
             where user_id = $1 and workspace_id is not distinct from $2 \
               and lower(name) = lower($3)",
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(name)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// 某个插件 fan-out 出来的全部技能（跨作用域：v1 的插件只写用户级）。
    pub async fn list_by_source_plugin(
        pool: &PgPool,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "select {COLUMNS} from skills \
             where user_id = $1 and source_plugin = $2 order by lower(name)"
        ))
        .bind(user_id)
        .bind(source_plugin)
        .fetch_all(pool)
        .await
    }

    /// 卸载插件：删掉它 fan-out 的全部技能行。返回受影响行数。
    pub async fn delete_by_source_plugin(
        pool: &PgPool,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query("delete from skills where user_id = $1 and source_plugin = $2")
            .bind(user_id)
            .bind(source_plugin)
            .execute(pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// 插件级启停：**不删行**，只翻 `enabled`。返回受影响行数。
    pub async fn set_enabled_by_source_plugin(
        pool: &PgPool,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "update skills set enabled = $3, updated_at = now() \
             where user_id = $1 and source_plugin = $2",
        )
        .bind(user_id)
        .bind(source_plugin)
        .bind(enabled)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }
}

//! 技能仓储。
//!
//! 并发原语（见 `0013_memory_skills.sql`）：
//! - `skills_user_scope_name` / `skills_workspace_scope_name` 两条**部分唯一索引**
//!   让"同名（大小写不敏感）"由数据库拒绝，不靠应用层先查再写；
//! - 作用域用 `workspace_id is not distinct from $n` 表达，`NULL`（用户级）与
//!   `Some(uuid)`（工作区级）走同一套 SQL；
//! - 更新是整行替换（`where id = $1`），最后写入者胜——技能内容没有并发合并语义。
//!
//! 批次 12c 的 provenance（`0023_plugin_provenance.sql`）：`source_plugin` 记录
//! 这行是哪个插件 fan-out 出来的（NULL = 用户自己建的），`enabled` 供插件级启停
//! 使用——停用不删行（否则用户的分支笔记 / 改名都会丢），只从投影里隐藏。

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
    pub source_plugin: Option<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, user_id, workspace_id, name, description, content, source_plugin, \
                       enabled, created_at, updated_at";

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

    /// 插入失败若是唯一冲突（`23505`），调用方翻成 409。
    // 列多但都是一行事实：拆 struct 只会把同样的字段在两层各写一遍。
    #[allow(clippy::too_many_arguments)]
    pub async fn insert(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        workspace_id: Option<Uuid>,
        name: &str,
        description: Option<&str>,
        content: &str,
        source_plugin: Option<&str>,
    ) -> Result<SkillRow, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "insert into skills \
             (id, user_id, workspace_id, name, description, content, source_plugin) \
             values ($1, $2, $3, $4, $5, $6, $7) returning {COLUMNS}"
        ))
        .bind(id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(name)
        .bind(description)
        .bind(content)
        .bind(source_plugin)
        .fetch_one(pool)
        .await
    }

    /// 整行替换。`None` = 该 id 不存在（调用方翻成 404）。
    ///
    /// **不动 provenance / enabled**：用户改技能内容不该把"这是插件装的"抹掉。
    pub async fn replace(
        pool: &PgPool,
        id: Uuid,
        name: &str,
        description: Option<&str>,
        content: &str,
    ) -> Result<Option<SkillRow>, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "update skills set name = $2, description = $3, content = $4, updated_at = now() \
             where id = $1 returning {COLUMNS}"
        ))
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(content)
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

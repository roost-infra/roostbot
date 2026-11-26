//! 技能仓储。
//!
//! 并发原语（见 `0013_memory_skills.sql`）：
//! - `skills_user_scope_name` / `skills_workspace_scope_name` 两条**部分唯一索引**
//!   让"同名（大小写不敏感）"由数据库拒绝，不靠应用层先查再写；
//! - 作用域用 `workspace_id is not distinct from $n` 表达，`NULL`（用户级）与
//!   `Some(uuid)`（工作区级）走同一套 SQL；
//! - 更新是整行替换（`where id = $1`），最后写入者胜——技能内容没有并发合并语义。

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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLUMNS: &str =
    "id, user_id, workspace_id, name, description, content, created_at, updated_at";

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
    pub async fn insert(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        workspace_id: Option<Uuid>,
        name: &str,
        description: Option<&str>,
        content: &str,
    ) -> Result<SkillRow, sqlx::Error> {
        sqlx::query_as::<_, SkillRow>(&format!(
            "insert into skills (id, user_id, workspace_id, name, description, content) \
             values ($1, $2, $3, $4, $5, $6) returning {COLUMNS}"
        ))
        .bind(id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(name)
        .bind(description)
        .bind(content)
        .fetch_one(pool)
        .await
    }

    /// 整行替换。`None` = 该 id 不存在（调用方翻成 404）。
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
}

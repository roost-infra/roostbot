//! 用户子代理模版的 Postgres 实现。
//!
//! 并发规则在 SQL 里：
//! - `create` 用主键 `(user_id, name)` 的唯一冲突表达"同名已存在"；
//! - `update` / `delete` 带 `version` 的 CAS（`where version = $n`），
//!   0 行受影响后再区分"不存在"与"版本冲突"。
//!
//! 不做"先查再写"：两个 pane / 一个 pane + agent 同时写时，数据库自己决定谁赢。

use async_trait::async_trait;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    UserSubAgent, UserSubAgentKind, UserSubAgentStore, UserSubAgentStoreError, UserSubAgentWrite,
};
use crate::StoreError;

#[derive(Debug, Clone)]
pub struct PgUserSubAgentStore {
    pool: PgPool,
}

impl PgUserSubAgentStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// 时间戳形状与其它存储一致（UTC、毫秒、`Z`）；字符串序 = 时间序。
const ROW_COLUMNS: &str = "user_id, name, kind, base_key, fields, instructions, roles, version, \
     updated_by, updated_thread_id, \
     to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, sqlx::FromRow)]
struct Row {
    user_id: String,
    name: String,
    kind: String,
    base_key: Option<String>,
    fields: Value,
    instructions: String,
    roles: Value,
    version: String,
    updated_by: Option<String>,
    updated_thread_id: Option<Uuid>,
    updated_at: String,
}

fn record_from_row(row: Row) -> Result<UserSubAgent, StoreError> {
    let kind = UserSubAgentKind::parse(&row.kind).ok_or_else(|| {
        StoreError::Unavailable(format!("user_subagents.kind 非法: {}", row.kind))
    })?;
    let roles = serde_json::from_value::<Vec<String>>(row.roles).unwrap_or_default();
    Ok(UserSubAgent {
        user_id: row.user_id,
        name: row.name,
        kind,
        base_key: row.base_key,
        fields: row.fields,
        instructions: row.instructions,
        roles,
        version: row.version,
        updated_by: row.updated_by,
        updated_thread_id: row.updated_thread_id.map(|id| id.to_string()),
        updated_at: row.updated_at,
    })
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(database) if database.code().as_deref() == Some("23505"))
}

fn roles_json(roles: &[String]) -> Value {
    serde_json::to_value(roles).unwrap_or_else(|_| Value::Array(Vec::new()))
}

impl PgUserSubAgentStore {
    async fn load_row(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<UserSubAgent>, StoreError> {
        let row = sqlx::query_as::<_, Row>(&format!(
            "select {ROW_COLUMNS} from user_subagents \
             where user_id = $1 and lower(name) = lower($2)"
        ))
        .bind(user_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        row.map(record_from_row).transpose()
    }

    async fn exists(&self, user_id: &str, name: &str) -> Result<bool, StoreError> {
        let found: Option<(i32,)> = sqlx::query_as(
            "select 1 from user_subagents where user_id = $1 and lower(name) = lower($2)",
        )
        .bind(user_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(found.is_some())
    }
}

#[async_trait]
impl UserSubAgentStore for PgUserSubAgentStore {
    async fn list(&self, user_id: &str) -> Result<Vec<UserSubAgent>, StoreError> {
        let rows = sqlx::query_as::<_, Row>(&format!(
            "select {ROW_COLUMNS} from user_subagents where user_id = $1 order by lower(name)"
        ))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        rows.into_iter().map(record_from_row).collect()
    }

    async fn get(&self, user_id: &str, name: &str) -> Result<Option<UserSubAgent>, StoreError> {
        self.load_row(user_id, name).await
    }

    async fn create(
        &self,
        user_id: &str,
        name: &str,
        write: UserSubAgentWrite,
    ) -> Result<UserSubAgent, UserSubAgentStoreError> {
        let result = sqlx::query_as::<_, Row>(&format!(
            "insert into user_subagents \
             (user_id, name, kind, base_key, fields, instructions, roles, version, \
              updated_by, updated_thread_id) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             returning {ROW_COLUMNS}"
        ))
        .bind(user_id)
        .bind(name)
        .bind(write.kind.as_str())
        .bind(write.base_key)
        .bind(write.fields)
        .bind(write.instructions)
        .bind(roles_json(&write.roles))
        .bind(write.version)
        .bind(write.updated_by)
        .bind(
            write
                .updated_thread_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok()),
        )
        .fetch_one(&self.pool)
        .await;
        match result {
            Ok(row) => record_from_row(row).map_err(UserSubAgentStoreError::Store),
            Err(err) if unique_violation(&err) => {
                Err(UserSubAgentStoreError::Exists(name.to_owned()))
            }
            Err(err) => Err(UserSubAgentStoreError::Store(db_error(&err))),
        }
    }

    async fn update(
        &self,
        user_id: &str,
        name: &str,
        write: UserSubAgentWrite,
        expected_version: &str,
    ) -> Result<UserSubAgent, UserSubAgentStoreError> {
        let result = sqlx::query_as::<_, Row>(&format!(
            "update user_subagents set \
                 kind = $4, base_key = $5, fields = $6, instructions = $7, roles = $8, \
                 version = $9, updated_by = $10, updated_thread_id = $11, updated_at = now() \
             where user_id = $1 and lower(name) = lower($2) and version = $3 \
             returning {ROW_COLUMNS}"
        ))
        .bind(user_id)
        .bind(name)
        .bind(expected_version)
        .bind(write.kind.as_str())
        .bind(write.base_key)
        .bind(write.fields)
        .bind(write.instructions)
        .bind(roles_json(&write.roles))
        .bind(write.version)
        .bind(write.updated_by)
        .bind(
            write
                .updated_thread_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok()),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| UserSubAgentStoreError::Store(db_error(&err)))?;
        match result {
            Some(row) => record_from_row(row).map_err(UserSubAgentStoreError::Store),
            None => {
                if self
                    .exists(user_id, name)
                    .await
                    .map_err(UserSubAgentStoreError::Store)?
                {
                    Err(UserSubAgentStoreError::VersionConflict(name.to_owned()))
                } else {
                    Err(UserSubAgentStoreError::NotFound(name.to_owned()))
                }
            }
        }
    }

    async fn delete(
        &self,
        user_id: &str,
        name: &str,
        expected_version: Option<&str>,
    ) -> Result<bool, UserSubAgentStoreError> {
        let result = match expected_version {
            Some(version) => {
                sqlx::query(
                    "delete from user_subagents \
                     where user_id = $1 and lower(name) = lower($2) and version = $3",
                )
                .bind(user_id)
                .bind(name)
                .bind(version)
                .execute(&self.pool)
                .await
            }
            None => {
                sqlx::query(
                    "delete from user_subagents where user_id = $1 and lower(name) = lower($2)",
                )
                .bind(user_id)
                .bind(name)
                .execute(&self.pool)
                .await
            }
        }
        .map_err(|err| UserSubAgentStoreError::Store(db_error(&err)))?;

        if result.rows_affected() > 0 {
            return Ok(true);
        }
        // CAS 失败：行在但版本不同 → 版本冲突；行不在 → 本来就没有。
        if expected_version.is_some()
            && self
                .exists(user_id, name)
                .await
                .map_err(UserSubAgentStoreError::Store)?
        {
            return Err(UserSubAgentStoreError::VersionConflict(name.to_owned()));
        }
        Ok(false)
    }
}

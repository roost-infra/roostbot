//! 技能存储的 Postgres 实现。

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use roostbot_db::{SkillRepo, SkillRow};
use sqlx::PgPool;
use uuid::Uuid;

use super::{NewSkill, SkillPatch, SkillRecord, SkillStore, SkillStoreError};

#[derive(Debug, Clone)]
pub struct PgSkillStore {
    pool: PgPool,
}

impl PgSkillStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn fmt_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn skill_record(row: SkillRow) -> SkillRecord {
    SkillRecord {
        id: row.id,
        user_id: row.user_id,
        workspace_id: row.workspace_id.map(WorkspaceId::from_uuid),
        name: row.name,
        description: row.description,
        content: row.content,
        source_plugin: row.source_plugin,
        enabled: row.enabled,
        created_at: fmt_time(row.created_at),
        updated_at: fmt_time(row.updated_at),
    }
}

/// 把数据库错误翻成存储错误：唯一冲突是**正常的业务冲突**（409），不是存储挂掉。
fn db_error(err: &sqlx::Error, name: &str) -> SkillStoreError {
    if let sqlx::Error::Database(database) = err
        && database.code().as_deref() == Some("23505")
    {
        return SkillStoreError::Conflict(name.to_owned());
    }
    SkillStoreError::Unavailable(err.to_string())
}

#[async_trait]
impl SkillStore for PgSkillStore {
    async fn list(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Vec<SkillRecord>, SkillStoreError> {
        SkillRepo::list(&self.pool, user_id, workspace_id.map(|id| id.as_uuid()))
            .await
            .map(|rows| rows.into_iter().map(skill_record).collect())
            .map_err(|err| db_error(&err, ""))
    }

    async fn get(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<Option<SkillRecord>, SkillStoreError> {
        SkillRepo::get(
            &self.pool,
            user_id,
            workspace_id.map(|id| id.as_uuid()),
            name,
        )
        .await
        .map(|row| row.map(skill_record))
        .map_err(|err| db_error(&err, name))
    }

    async fn create(&self, skill: NewSkill) -> Result<SkillRecord, SkillStoreError> {
        SkillRepo::insert(
            &self.pool,
            Uuid::now_v7(),
            &skill.user_id,
            skill.workspace_id.map(|id| id.as_uuid()),
            &skill.name,
            skill.description.as_deref(),
            &skill.content,
            skill.source_plugin.as_deref(),
        )
        .await
        .map(skill_record)
        .map_err(|err| db_error(&err, &skill.name))
    }

    async fn update(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
        patch: SkillPatch,
    ) -> Result<SkillRecord, SkillStoreError> {
        let existing = self
            .get(user_id, workspace_id, name)
            .await?
            .ok_or_else(|| SkillStoreError::NotFound(name.to_owned()))?;

        let name = patch.name.unwrap_or(existing.name);
        let description = patch.description.unwrap_or(existing.description);
        let content = patch.content.unwrap_or(existing.content);

        SkillRepo::replace(
            &self.pool,
            existing.id,
            &name,
            description.as_deref(),
            &content,
        )
        .await
        .map_err(|err| db_error(&err, &name))?
        .map(skill_record)
        .ok_or(SkillStoreError::NotFound(name))
    }

    async fn delete(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<bool, SkillStoreError> {
        SkillRepo::delete(
            &self.pool,
            user_id,
            workspace_id.map(|id| id.as_uuid()),
            name,
        )
        .await
        .map(|rows| rows > 0)
        .map_err(|err| db_error(&err, name))
    }

    async fn list_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<SkillRecord>, SkillStoreError> {
        SkillRepo::list_by_source_plugin(&self.pool, user_id, source_plugin)
            .await
            .map(|rows| rows.into_iter().map(skill_record).collect())
            .map_err(|err| db_error(&err, source_plugin))
    }

    async fn delete_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<u64, SkillStoreError> {
        SkillRepo::delete_by_source_plugin(&self.pool, user_id, source_plugin)
            .await
            .map_err(|err| db_error(&err, source_plugin))
    }

    async fn set_enabled_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, SkillStoreError> {
        SkillRepo::set_enabled_by_source_plugin(&self.pool, user_id, source_plugin, enabled)
            .await
            .map_err(|err| db_error(&err, source_plugin))
    }
}

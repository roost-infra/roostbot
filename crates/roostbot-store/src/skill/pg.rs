//! 技能存储的 Postgres 实现。

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use roostbot_db::{SkillRepo, SkillRow, SkillWrite};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    NewSkill, SkillPatch, SkillRecord, SkillStore, SkillStoreError, effective_files, recompute_meta,
};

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

/// jsonb → `BTreeMap`。列的形状由写路径保证；坏数据按空树处理（读路径不该 500）。
fn map_from_json(value: &serde_json::Value) -> BTreeMap<String, String> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

fn list_from_json(value: &serde_json::Value) -> Vec<String> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

fn json_object(files: &BTreeMap<String, String>) -> serde_json::Value {
    serde_json::to_value(files).unwrap_or_else(|_| serde_json::json!({}))
}

fn json_array(values: &[String]) -> serde_json::Value {
    serde_json::to_value(values).unwrap_or_else(|_| serde_json::json!([]))
}

fn skill_record(row: SkillRow) -> SkillRecord {
    SkillRecord {
        id: row.id,
        user_id: row.user_id,
        workspace_id: row.workspace_id.map(WorkspaceId::from_uuid),
        name: row.name,
        description: row.description,
        content: row.content,
        files: map_from_json(&row.files),
        entry_path: row.entry_path,
        content_hash: row.content_hash,
        file_count: u32::try_from(row.file_count).unwrap_or(0),
        command: row.command,
        allowed_tools: list_from_json(&row.allowed_tools),
        confirmed: row.confirmed,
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
        let (content_hash, file_count) = skill.content_hash_and_count();
        let files = json_object(&skill.effective_files());
        let allowed_tools = json_array(&skill.allowed_tools);
        let write = SkillWrite {
            name: &skill.name,
            description: skill.description.as_deref(),
            content: &skill.content,
            files: &files,
            entry_path: &skill.entry_path,
            content_hash: &content_hash,
            file_count: i32::try_from(file_count).unwrap_or(i32::MAX),
            command: skill.command.as_deref(),
            allowed_tools: &allowed_tools,
            confirmed: skill.confirmed,
        };
        SkillRepo::insert(
            &self.pool,
            Uuid::now_v7(),
            &skill.user_id,
            skill.workspace_id.map(|id| id.as_uuid()),
            skill.source_plugin.as_deref(),
            &write,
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

        let new_name = patch.name.unwrap_or_else(|| existing.name.clone());
        let description = patch
            .description
            .unwrap_or_else(|| existing.description.clone());
        let entry_path = patch
            .entry_path
            .unwrap_or_else(|| existing.entry_path.clone());
        // 文件树优先：`content` 与 `files` 同时给时以 `files` 为准。
        let (files, content) = if let Some(files) = patch.files {
            let content = files.get(&entry_path).cloned().unwrap_or_default();
            (files, content)
        } else if let Some(content) = patch.content {
            // 单文件正文：回退到 `content`（清掉旧文件树，读时再回退）。
            (BTreeMap::new(), content)
        } else {
            (existing.files.clone(), existing.content.clone())
        };
        let effective = effective_files(&files, &entry_path, &content);
        let (content_hash, file_count) = recompute_meta(&files, &entry_path, &content);
        let allowed_tools = patch
            .allowed_tools
            .unwrap_or_else(|| existing.allowed_tools.clone());
        let confirmed = patch.confirmed.unwrap_or(existing.confirmed);
        let command = patch.command.unwrap_or_else(|| existing.command.clone());

        let files_json = json_object(&effective);
        let allowed_tools_json = json_array(&allowed_tools);
        let write = SkillWrite {
            name: &new_name,
            description: description.as_deref(),
            content: &content,
            files: &files_json,
            entry_path: &entry_path,
            content_hash: &content_hash,
            file_count: i32::try_from(file_count).unwrap_or(i32::MAX),
            command: command.as_deref(),
            allowed_tools: &allowed_tools_json,
            confirmed,
        };
        let mut record = SkillRepo::replace(&self.pool, existing.id, &write)
            .await
            .map_err(|err| db_error(&err, &new_name))?
            .map(skill_record)
            .ok_or_else(|| SkillStoreError::NotFound(new_name.clone()))?;
        if let Some(enabled) = patch.enabled
            && enabled != record.enabled
        {
            record = SkillRepo::set_enabled(&self.pool, existing.id, enabled)
                .await
                .map_err(|err| db_error(&err, &new_name))?
                .map(skill_record)
                .ok_or(SkillStoreError::NotFound(new_name))?;
        }
        Ok(record)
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

    async fn move_scope(
        &self,
        user_id: &str,
        from: Option<WorkspaceId>,
        name: &str,
        to: Option<WorkspaceId>,
        new_name: Option<&str>,
    ) -> Result<SkillRecord, SkillStoreError> {
        SkillRepo::move_scope(
            &self.pool,
            user_id,
            from.map(|id| id.as_uuid()),
            name,
            to.map(|id| id.as_uuid()),
            new_name,
        )
        .await
        .map_err(|err| db_error(&err, name))?
        .map(skill_record)
        .ok_or_else(|| SkillStoreError::NotFound(name.to_owned()))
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

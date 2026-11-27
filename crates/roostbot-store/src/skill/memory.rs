//! 技能存储的内存实现：契约测试与无数据库模式用。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use uuid::Uuid;

use super::{NewSkill, SkillPatch, SkillRecord, SkillStore, SkillStoreError, recompute_meta};

/// 作用域 + 小写名字 = 唯一键（与 Postgres 的 `lower(name)` 唯一索引同语义）。
type SkillKey = (String, Option<WorkspaceId>, String);

#[derive(Debug, Default)]
pub struct MemorySkillStore {
    inner: Mutex<HashMap<SkillKey, SkillRecord>>,
}

impl MemorySkillStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn key(user_id: &str, workspace_id: Option<WorkspaceId>, name: &str) -> SkillKey {
    (user_id.to_owned(), workspace_id, name.to_lowercase())
}

#[async_trait]
impl SkillStore for MemorySkillStore {
    async fn list(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Vec<SkillRecord>, SkillStoreError> {
        let inner = self.inner.lock().expect("技能存储锁未被毒化");
        let mut records: Vec<SkillRecord> = inner
            .values()
            .filter(|record| record.user_id == user_id && record.workspace_id == workspace_id)
            .cloned()
            .collect();
        records.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase()));
        Ok(records)
    }

    async fn get(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<Option<SkillRecord>, SkillStoreError> {
        let inner = self.inner.lock().expect("技能存储锁未被毒化");
        Ok(inner.get(&key(user_id, workspace_id, name)).cloned())
    }

    async fn create(&self, skill: NewSkill) -> Result<SkillRecord, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        let skill_key = key(&skill.user_id, skill.workspace_id, &skill.name);
        if inner.contains_key(&skill_key) {
            return Err(SkillStoreError::Conflict(skill.name));
        }
        // 斜杠命令在作用域内唯一（Postgres 侧由部分唯一索引表达）。
        if let Some(command) = &skill.command
            && inner.values().any(|existing| {
                existing.user_id == skill.user_id
                    && existing.workspace_id == skill.workspace_id
                    && existing
                        .command
                        .as_deref()
                        .is_some_and(|other| other.eq_ignore_ascii_case(command))
            })
        {
            return Err(SkillStoreError::Conflict(command.clone()));
        }
        let (content_hash, file_count) = skill.content_hash_and_count();
        let now = now_rfc3339();
        let record = SkillRecord {
            id: Uuid::now_v7(),
            user_id: skill.user_id,
            workspace_id: skill.workspace_id,
            name: skill.name,
            description: skill.description,
            content: skill.content,
            files: skill.files,
            entry_path: skill.entry_path,
            content_hash,
            file_count,
            command: skill.command,
            allowed_tools: skill.allowed_tools,
            confirmed: skill.confirmed,
            source_plugin: skill.source_plugin,
            enabled: true,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.insert(skill_key, record.clone());
        Ok(record)
    }

    async fn update(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
        patch: SkillPatch,
    ) -> Result<SkillRecord, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        let skill_key = key(user_id, workspace_id, name);
        let Some(mut record) = inner.get(&skill_key).cloned() else {
            return Err(SkillStoreError::NotFound(name.to_owned()));
        };

        if let Some(description) = patch.description {
            record.description = description;
        }
        // 文件树优先：`content` 与 `files` 同时给时以 `files` 为准，
        // 并把 content 同步成条目正文（任何还只看 content 的读路径继续正确）。
        let files_given = patch.files.is_some();
        if let Some(files) = patch.files {
            record.files = files;
        }
        if let Some(entry_path) = patch.entry_path {
            record.entry_path = entry_path;
        }
        if !files_given && let Some(content) = patch.content {
            record.files.clear();
            record.content = content;
        }
        if files_given {
            record.content = record
                .files
                .get(&record.entry_path)
                .cloned()
                .unwrap_or_default();
        }
        if let Some(command) = patch.command {
            record.command = command;
        }
        if let Some(allowed_tools) = patch.allowed_tools {
            record.allowed_tools = allowed_tools;
        }
        if let Some(confirmed) = patch.confirmed {
            record.confirmed = confirmed;
        }
        if let Some(enabled) = patch.enabled {
            record.enabled = enabled;
        }
        let (content_hash, file_count) =
            recompute_meta(&record.files, &record.entry_path, &record.content);
        record.content_hash = content_hash;
        record.file_count = file_count;

        if let Some(new_name) = patch.name
            && new_name != record.name
        {
            let new_key = key(user_id, workspace_id, &new_name);
            if inner.contains_key(&new_key) {
                return Err(SkillStoreError::Conflict(new_name));
            }
            inner.remove(&skill_key);
            record.name = new_name;
            record.updated_at = now_rfc3339();
            inner.insert(new_key, record.clone());
            return Ok(record);
        }
        record.updated_at = now_rfc3339();
        inner.insert(skill_key, record.clone());
        Ok(record)
    }

    async fn delete(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<bool, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        Ok(inner.remove(&key(user_id, workspace_id, name)).is_some())
    }

    async fn move_scope(
        &self,
        user_id: &str,
        from: Option<WorkspaceId>,
        name: &str,
        to: Option<WorkspaceId>,
        new_name: Option<&str>,
    ) -> Result<SkillRecord, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        let from_key = key(user_id, from, name);
        let Some(mut record) = inner.get(&from_key).cloned() else {
            return Err(SkillStoreError::NotFound(name.to_owned()));
        };
        let target_name = new_name.unwrap_or(&record.name).to_owned();
        let to_key = key(user_id, to, &target_name);
        if to_key != from_key && inner.contains_key(&to_key) {
            return Err(SkillStoreError::Conflict(target_name));
        }
        // 换作用域时 `workspace_id` 是行的一部分（Postgres 里是 UPDATE 的一列）。
        record.workspace_id = to;
        record.name.clone_from(&target_name);
        record.updated_at = now_rfc3339();
        inner.remove(&from_key);
        inner.insert(to_key, record.clone());
        Ok(record)
    }

    async fn list_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<SkillRecord>, SkillStoreError> {
        let inner = self.inner.lock().expect("技能存储锁未被毒化");
        let mut records: Vec<SkillRecord> = inner
            .values()
            .filter(|record| {
                record.user_id == user_id && record.source_plugin.as_deref() == Some(source_plugin)
            })
            .cloned()
            .collect();
        records.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase()));
        Ok(records)
    }

    async fn delete_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<u64, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        let keys: Vec<SkillKey> = inner
            .iter()
            .filter(|(_, record)| {
                record.user_id == user_id && record.source_plugin.as_deref() == Some(source_plugin)
            })
            .map(|(key, _)| key.clone())
            .collect();
        let removed = keys.len() as u64;
        for key in keys {
            inner.remove(&key);
        }
        Ok(removed)
    }

    async fn set_enabled_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        let mut changed = 0u64;
        for record in inner.values_mut() {
            if record.user_id == user_id && record.source_plugin.as_deref() == Some(source_plugin) {
                record.enabled = enabled;
                record.updated_at = now_rfc3339();
                changed += 1;
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::{DEFAULT_ENTRY_PATH, tree_hash};
    use super::*;

    fn draft(name: &str, content: &str) -> NewSkill {
        NewSkill::new("user-alice", None, name, content)
    }

    fn multi() -> BTreeMap<String, String> {
        BTreeMap::from([
            (DEFAULT_ENTRY_PATH.to_owned(), "# 多文件\n".to_owned()),
            ("references/a.md".to_owned(), "参考\n".to_owned()),
            ("scripts/x.py".to_owned(), "print(1)\n".to_owned()),
        ])
    }

    #[tokio::test]
    async fn create_get_list_delete_round_trip() {
        let store = MemorySkillStore::new();
        let created = store
            .create(draft("review", "检查 diff"))
            .await
            .expect("建技能");
        assert_eq!(created.name, "review");
        // 旧路径（只有 content）仍然有一个有效文件树。
        assert_eq!(
            created.effective_files().get(DEFAULT_ENTRY_PATH),
            Some(&"检查 diff".to_owned())
        );
        assert_eq!(created.file_count, 1);
        assert_eq!(created.content_hash, tree_hash(&created.effective_files()));

        let listed = store.list("user-alice", None).await.expect("列技能");
        assert_eq!(listed.len(), 1);

        let fetched = store
            .get("user-alice", None, "REVIEW")
            .await
            .expect("查技能")
            .expect("大小写不敏感");
        assert_eq!(fetched.content, "检查 diff");

        assert!(
            store
                .delete("user-alice", None, "review")
                .await
                .expect("删技能")
        );
        assert!(
            !store
                .delete("user-alice", None, "review")
                .await
                .expect("再删")
        );
        assert!(store.list("user-alice", None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn multi_file_round_trip_keeps_tree_and_hash() {
        let store = MemorySkillStore::new();
        let files = multi();
        let entry = files.get(DEFAULT_ENTRY_PATH).cloned().unwrap();
        let record = store
            .create(
                draft("mine", &entry)
                    .with_files(files.clone())
                    .with_allowed_tools(vec!["Read".to_owned()])
                    .with_command(Some("mine-cmd".to_owned())),
            )
            .await
            .expect("建多文件技能");
        assert_eq!(record.file_count, 3);
        assert_eq!(record.files, files);
        assert_eq!(record.content, entry, "content 同步成条目正文");
        assert_eq!(record.allowed_tools, vec!["Read".to_owned()]);
        assert_eq!(record.command.as_deref(), Some("mine-cmd"));
        assert_eq!(record.content_hash, tree_hash(&files));

        // 命令别名在作用域内唯一。
        let err = store
            .create(draft("other", "x").with_command(Some("MINE-CMD".to_owned())))
            .await
            .expect_err("别名冲突");
        assert!(matches!(err, SkillStoreError::Conflict(_)), "{err:?}");
    }

    #[tokio::test]
    async fn duplicate_name_is_conflict_and_scopes_are_isolated() {
        let store = MemorySkillStore::new();
        store.create(draft("review", "a")).await.expect("建技能");
        let err = store
            .create(draft("Review", "b"))
            .await
            .expect_err("同名（大小写不敏感）必须冲突");
        assert!(matches!(err, SkillStoreError::Conflict(_)), "{err:?}");

        let workspace = WorkspaceId::now();
        store
            .create(NewSkill::new(
                "user-alice",
                Some(workspace),
                "review",
                "workspace 版本",
            ))
            .await
            .expect("另一个作用域可以同名");
        assert_eq!(store.list("user-alice", None).await.unwrap().len(), 1);
        assert_eq!(
            store
                .list("user-alice", Some(workspace))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(store.get("user-bob", None, "review").await.unwrap(), None);
    }

    #[tokio::test]
    async fn patch_updates_content_and_renames() {
        let store = MemorySkillStore::new();
        store.create(draft("old", "v1")).await.expect("建技能");
        store.create(draft("taken", "x")).await.expect("建技能");

        let updated = store
            .update(
                "user-alice",
                None,
                "old",
                SkillPatch {
                    description: Some(Some("新描述".to_owned())),
                    content: Some("v2".to_owned()),
                    ..SkillPatch::default()
                },
            )
            .await
            .expect("更新");
        assert_eq!(updated.content, "v2");
        assert_eq!(updated.description.as_deref(), Some("新描述"));

        // 多文件更新：content 跟着条目正文走，哈希重算。
        let files = multi();
        let updated = store
            .update(
                "user-alice",
                None,
                "old",
                SkillPatch {
                    files: Some(files.clone()),
                    enabled: Some(false),
                    confirmed: Some(false),
                    ..SkillPatch::default()
                },
            )
            .await
            .expect("更新文件树");
        assert_eq!(updated.file_count, 3);
        assert_eq!(updated.content_hash, tree_hash(&files));
        assert!(!updated.enabled);
        assert!(!updated.confirmed);

        let renamed = store
            .update(
                "user-alice",
                None,
                "old",
                SkillPatch {
                    name: Some("new".to_owned()),
                    ..SkillPatch::default()
                },
            )
            .await
            .expect("改名");
        assert_eq!(renamed.name, "new");
        assert!(
            store
                .get("user-alice", None, "old")
                .await
                .unwrap()
                .is_none()
        );

        let err = store
            .update(
                "user-alice",
                None,
                "new",
                SkillPatch {
                    name: Some("taken".to_owned()),
                    ..SkillPatch::default()
                },
            )
            .await
            .expect_err("改成已存在的名字必须冲突");
        assert!(matches!(err, SkillStoreError::Conflict(_)), "{err:?}");

        let missing = store
            .update("user-alice", None, "ghost", SkillPatch::default())
            .await
            .expect_err("不存在必须报 NotFound");
        assert!(
            matches!(missing, SkillStoreError::NotFound(_)),
            "{missing:?}"
        );
    }

    #[tokio::test]
    async fn move_scope_renames_and_changes_tier() {
        let store = MemorySkillStore::new();
        store.create(draft("review", "x")).await.expect("建技能");
        let workspace = WorkspaceId::now();

        let moved = store
            .move_scope(
                "user-alice",
                None,
                "review",
                Some(workspace),
                Some("code-review"),
            )
            .await
            .expect("换作用域 + 改名");
        assert_eq!(moved.name, "code-review");
        assert_eq!(moved.workspace_id, Some(workspace));
        assert!(
            store
                .get("user-alice", None, "review")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get("user-alice", Some(workspace), "code-review")
                .await
                .unwrap()
                .is_some()
        );

        // 目标作用域重名 → 冲突。
        store
            .create(NewSkill::new("user-alice", Some(workspace), "taken", "y"))
            .await
            .expect("建目标作用域技能");
        let err = store
            .move_scope(
                "user-alice",
                Some(workspace),
                "code-review",
                Some(workspace),
                Some("taken"),
            )
            .await
            .expect_err("目标重名必须冲突");
        assert!(matches!(err, SkillStoreError::Conflict(_)), "{err:?}");

        let missing = store
            .move_scope("user-alice", None, "ghost", None, None)
            .await
            .expect_err("不存在必须报 NotFound");
        assert!(
            matches!(missing, SkillStoreError::NotFound(_)),
            "{missing:?}"
        );
    }

    #[tokio::test]
    async fn provenance_bulk_ops_only_touch_the_plugin_rows() {
        let store = MemorySkillStore::new();
        store
            .create(draft("mine", "用户自己的"))
            .await
            .expect("建技能");
        let from_plugin =
            draft("review", "插件装的").with_source_plugin(Some("market-brief".to_owned()));
        store.create(from_plugin).await.expect("建插件技能");

        assert_eq!(
            store
                .list_by_source_plugin("user-alice", "market-brief")
                .await
                .unwrap()
                .len(),
            1
        );

        // 停用不删行：用户自己的那条字段不变。
        assert_eq!(
            store
                .set_enabled_by_source_plugin("user-alice", "market-brief", false)
                .await
                .unwrap(),
            1
        );
        let records = store.list("user-alice", None).await.unwrap();
        assert_eq!(records.len(), 2);
        let plugin_skill = records
            .iter()
            .find(|r| r.name == "review")
            .expect("插件技能");
        assert!(!plugin_skill.enabled);
        assert!(
            records
                .iter()
                .find(|r| r.name == "mine")
                .expect("自己的")
                .enabled
        );

        // 卸载只删 provenance 匹配的行。
        assert_eq!(
            store
                .delete_by_source_plugin("user-alice", "market-brief")
                .await
                .unwrap(),
            1
        );
        let names: Vec<String> = store
            .list("user-alice", None)
            .await
            .unwrap()
            .into_iter()
            .map(|record| record.name)
            .collect();
        assert_eq!(names, vec!["mine"]);
    }
}

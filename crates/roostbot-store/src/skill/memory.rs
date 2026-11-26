//! 技能存储的内存实现：契约测试与无数据库模式用。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use uuid::Uuid;

use super::{NewSkill, SkillPatch, SkillRecord, SkillStore, SkillStoreError};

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
        Ok(inner
            .get(&(user_id.to_owned(), workspace_id, name.to_lowercase()))
            .cloned())
    }

    async fn create(&self, skill: NewSkill) -> Result<SkillRecord, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        let key = (
            skill.user_id.clone(),
            skill.workspace_id,
            skill.name.to_lowercase(),
        );
        if inner.contains_key(&key) {
            return Err(SkillStoreError::Conflict(skill.name));
        }
        let now = now_rfc3339();
        let record = SkillRecord {
            id: Uuid::now_v7(),
            user_id: skill.user_id,
            workspace_id: skill.workspace_id,
            name: skill.name,
            description: skill.description,
            content: skill.content,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.insert(key, record.clone());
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
        let key = (user_id.to_owned(), workspace_id, name.to_lowercase());
        let Some(mut record) = inner.get(&key).cloned() else {
            return Err(SkillStoreError::NotFound(name.to_owned()));
        };

        if let Some(description) = patch.description {
            record.description = description;
        }
        if let Some(content) = patch.content {
            record.content = content;
        }
        if let Some(new_name) = patch.name
            && new_name != record.name
        {
            let new_key = (user_id.to_owned(), workspace_id, new_name.to_lowercase());
            if inner.contains_key(&new_key) {
                return Err(SkillStoreError::Conflict(new_name));
            }
            inner.remove(&key);
            record.name = new_name;
            record.updated_at = now_rfc3339();
            inner.insert(new_key, record.clone());
            return Ok(record);
        }
        record.updated_at = now_rfc3339();
        inner.insert(key, record.clone());
        Ok(record)
    }

    async fn delete(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<bool, SkillStoreError> {
        let mut inner = self.inner.lock().expect("技能存储锁未被毒化");
        Ok(inner
            .remove(&(user_id.to_owned(), workspace_id, name.to_lowercase()))
            .is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(name: &str, content: &str) -> NewSkill {
        NewSkill {
            user_id: "user-alice".to_owned(),
            workspace_id: None,
            name: name.to_owned(),
            description: None,
            content: content.to_owned(),
        }
    }

    #[tokio::test]
    async fn create_get_list_delete_round_trip() {
        let store = MemorySkillStore::new();
        let created = store
            .create(draft("review", "检查 diff"))
            .await
            .expect("建技能");
        assert_eq!(created.name, "review");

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
            .create(NewSkill {
                workspace_id: Some(workspace),
                ..draft("review", "workspace 版本")
            })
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
}

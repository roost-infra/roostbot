//! 分享链接存储的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现保持一致：`code` 冲突 → `Conflict`；`update` 不存在 → `None`；
//! 撤销只改 `revoked_at`，**不删行**（列表里要能展示"已撤销"）。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use uuid::Uuid;

use crate::StoreError;
use crate::share_link::{NewShareLink, ShareLink, ShareLinkPatch, ShareLinkStore};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Debug, Default)]
pub struct MemoryShareLinkStore {
    links: Mutex<HashMap<String, ShareLink>>,
}

impl MemoryShareLinkStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ShareLinkStore for MemoryShareLinkStore {
    async fn create(&self, link: NewShareLink) -> Result<ShareLink, StoreError> {
        let mut links = self.links.lock().expect("分享链接存储锁未被毒化");
        if links.contains_key(&link.code) {
            return Err(StoreError::Conflict(format!("分享码已存在: {}", link.code)));
        }
        let timestamp = now();
        let stored = ShareLink {
            code: link.code.clone(),
            workspace_id: link.workspace_id,
            thread_id: link.thread_id,
            created_by: link.created_by,
            title: link.title,
            shared_at: timestamp.clone(),
            revoked_at: None,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        links.insert(stored.code.clone(), stored.clone());
        Ok(stored)
    }

    async fn get(&self, code: &str) -> Result<Option<ShareLink>, StoreError> {
        Ok(self
            .links
            .lock()
            .expect("分享链接存储锁未被毒化")
            .get(code)
            .cloned())
    }

    async fn get_by_thread(&self, thread_id: Uuid) -> Result<Option<ShareLink>, StoreError> {
        Ok(self
            .links
            .lock()
            .expect("分享链接存储锁未被毒化")
            .values()
            .find(|link| link.thread_id == Some(thread_id))
            .cloned())
    }

    async fn list(&self, workspace_id: Uuid, limit: usize) -> Result<Vec<ShareLink>, StoreError> {
        let links = self.links.lock().expect("分享链接存储锁未被毒化");
        let mut found: Vec<ShareLink> = links
            .values()
            .filter(|link| link.workspace_id == workspace_id)
            .cloned()
            .collect();
        // 与 PG 的 `order by created_at desc` 一致；同毫秒按 code 稳定排序。
        found.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| left.code.cmp(&right.code))
        });
        found.truncate(limit);
        Ok(found)
    }

    async fn update(
        &self,
        code: &str,
        patch: ShareLinkPatch,
    ) -> Result<Option<ShareLink>, StoreError> {
        let mut links = self.links.lock().expect("分享链接存储锁未被毒化");
        let Some(link) = links.get_mut(code) else {
            return Ok(None);
        };
        if let Some(title) = patch.title {
            link.title = title;
        }
        if let Some(revoked) = patch.revoked {
            link.revoked_at = match (revoked, link.revoked_at.clone()) {
                (true, None) => Some(now()),
                (true, existing) => existing,
                (false, _) => None,
            };
        }
        link.updated_at = now();
        Ok(Some(link.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_link(code: &str, workspace_id: Uuid) -> NewShareLink {
        NewShareLink {
            code: code.to_owned(),
            workspace_id,
            thread_id: None,
            created_by: "user-alice".to_owned(),
            title: Some("测试".to_owned()),
        }
    }

    #[tokio::test]
    async fn duplicate_code_is_conflict_and_revoke_is_not_delete() {
        let store = MemoryShareLinkStore::new();
        let workspace_id = Uuid::now_v7();
        let created = store
            .create(new_link("AB12CD34", workspace_id))
            .await
            .expect("建链接");
        assert!(created.is_active());

        let duplicate = store.create(new_link("AB12CD34", workspace_id)).await;
        assert!(matches!(duplicate, Err(StoreError::Conflict(_))));

        let revoked = store
            .update(
                "AB12CD34",
                ShareLinkPatch {
                    title: None,
                    revoked: Some(true),
                },
            )
            .await
            .expect("撤销")
            .expect("链接存在");
        assert!(!revoked.is_active());
        assert!(revoked.revoked_at.is_some());

        // 撤销不删行：列表里还能看到（前端展示"已撤销"）。
        let listed = store.list(workspace_id, 10).await.expect("列表");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].code, "AB12CD34");
        assert!(listed[0].revoked_at.is_some());

        // 恢复：撤销时间清空。
        let restored = store
            .update(
                "AB12CD34",
                ShareLinkPatch {
                    title: None,
                    revoked: Some(false),
                },
            )
            .await
            .expect("恢复")
            .expect("链接存在");
        assert!(restored.is_active());

        // 不存在 → None（API 翻成 404）。
        let missing = store
            .update(
                "ZZZZZZZZ",
                ShareLinkPatch {
                    title: None,
                    revoked: Some(true),
                },
            )
            .await
            .expect("查询");
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn list_filters_by_workspace() {
        let store = MemoryShareLinkStore::new();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        store.create(new_link("AAAA2222", first)).await.unwrap();
        store.create(new_link("BBBB3333", second)).await.unwrap();

        let listed = store.list(first, 10).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspace_id, first);
    }
}

//! 内置 Bot 市场 journal 的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现一致：append-only、`created_at desc`、归属过滤在存储层。
//! 时间戳用 RFC 3339（UTC，毫秒），与迁移里 `timestamptz::text` 的排序语义一致。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use uuid::Uuid;

use super::{BotMarketInstall, BotMarketStore, NewBotMarketInstall};
use crate::StoreError;

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Default)]
pub struct MemoryBotMarketStore {
    installs: Mutex<HashMap<Uuid, BotMarketInstall>>,
}

impl MemoryBotMarketStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// 与 Postgres 的 `order by created_at desc, id desc` 对齐。
fn newest_first(installs: &mut [BotMarketInstall]) {
    installs.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then(right.id.cmp(&left.id))
    });
}

#[async_trait]
impl BotMarketStore for MemoryBotMarketStore {
    async fn insert(&self, install: NewBotMarketInstall) -> Result<BotMarketInstall, StoreError> {
        let mut installs = self.installs.lock().expect("Bot 市场 journal 锁未被毒化");
        if installs.contains_key(&install.id) {
            return Err(StoreError::Conflict(format!(
                "安装记录已存在: {}",
                install.id
            )));
        }
        let stored = BotMarketInstall {
            id: install.id,
            user_id: install.user_id,
            slug: install.slug,
            version: install.version,
            workspace_id: install.workspace_id,
            bot_id: install.bot_id,
            created_at: now_rfc3339(),
        };
        installs.insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn list(&self, user_id: &str) -> Result<Vec<BotMarketInstall>, StoreError> {
        let installs = self.installs.lock().expect("Bot 市场 journal 锁未被毒化");
        let mut found: Vec<BotMarketInstall> = installs
            .values()
            .filter(|install| install.user_id == user_id)
            .cloned()
            .collect();
        newest_first(&mut found);
        Ok(found)
    }

    async fn installed_slugs(&self, user_id: &str) -> Result<HashSet<String>, StoreError> {
        let installs = self.installs.lock().expect("Bot 市场 journal 锁未被毒化");
        Ok(installs
            .values()
            .filter(|install| install.user_id == user_id)
            .map(|install| install.slug.clone())
            .collect())
    }

    async fn installs_for_slug(
        &self,
        user_id: &str,
        slug: &str,
    ) -> Result<Vec<BotMarketInstall>, StoreError> {
        let installs = self.installs.lock().expect("Bot 市场 journal 锁未被毒化");
        let mut found: Vec<BotMarketInstall> = installs
            .values()
            .filter(|install| install.user_id == user_id && install.slug == slug)
            .cloned()
            .collect();
        newest_first(&mut found);
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(user: &str, slug: &str) -> NewBotMarketInstall {
        NewBotMarketInstall {
            id: Uuid::now_v7(),
            user_id: user.to_owned(),
            slug: slug.to_owned(),
            version: "1.0.0".to_owned(),
            workspace_id: Uuid::now_v7(),
            bot_id: Uuid::now_v7(),
        }
    }

    #[tokio::test]
    async fn journal_is_append_only_and_per_user() {
        let store = MemoryBotMarketStore::new();
        let first = store
            .insert(install("user-a", "a-share-researcher"))
            .await
            .expect("插入");
        let second = store
            .insert(install("user-a", "earnings-reader"))
            .await
            .expect("插入");
        store
            .insert(install("user-b", "a-share-researcher"))
            .await
            .expect("插入");

        assert_eq!(store.list("user-a").await.expect("list").len(), 2);
        assert_eq!(store.list("user-b").await.expect("list").len(), 1);
        assert!(store.insert(install("user-b", "x")).await.is_ok());

        let slugs = store.installed_slugs("user-a").await.expect("slugs");
        assert!(slugs.contains("a-share-researcher"));
        assert!(slugs.contains("earnings-reader"));
        assert_eq!(slugs.len(), 2);

        let for_slug = store
            .installs_for_slug("user-a", "a-share-researcher")
            .await
            .expect("installs_for_slug");
        assert_eq!(for_slug.len(), 1);
        assert_eq!(for_slug[0].id, first.id);
        assert_eq!(second.user_id, "user-a");
    }

    #[tokio::test]
    async fn duplicate_ids_conflict() {
        let store = MemoryBotMarketStore::new();
        let one = install("user-a", "a-share-researcher");
        store.insert(one.clone()).await.expect("首次插入");
        assert!(matches!(
            store.insert(one).await,
            Err(StoreError::Conflict(_))
        ));
    }
}

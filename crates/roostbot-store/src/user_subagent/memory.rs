//! 用户子代理模版的内存实现：契约测试与无数据库模式用。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};

use super::{UserSubAgent, UserSubAgentStore, UserSubAgentStoreError, UserSubAgentWrite};
use crate::StoreError;

/// `(user_id, 小写名字)` = 唯一键（与 Postgres 的主键 / 大小写不敏感查询同语义）。
type Key = (String, String);

#[derive(Debug, Default)]
pub struct MemoryUserSubAgentStore {
    inner: Mutex<HashMap<Key, UserSubAgent>>,
}

impl MemoryUserSubAgentStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn key(user_id: &str, name: &str) -> Key {
    (user_id.to_owned(), name.to_lowercase())
}

fn row(user_id: &str, name: &str, write: UserSubAgentWrite, updated_at: String) -> UserSubAgent {
    UserSubAgent {
        user_id: user_id.to_owned(),
        name: name.to_owned(),
        kind: write.kind,
        base_key: write.base_key,
        fields: write.fields,
        instructions: write.instructions,
        roles: write.roles,
        version: write.version,
        updated_by: write.updated_by,
        updated_thread_id: write.updated_thread_id,
        updated_at,
    }
}

#[async_trait]
impl UserSubAgentStore for MemoryUserSubAgentStore {
    async fn list(&self, user_id: &str) -> Result<Vec<UserSubAgent>, StoreError> {
        let inner = self.inner.lock().expect("用户子代理存储锁未被毒化");
        let mut rows: Vec<UserSubAgent> = inner
            .values()
            .filter(|row| row.user_id == user_id)
            .cloned()
            .collect();
        rows.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase()));
        Ok(rows)
    }

    async fn get(&self, user_id: &str, name: &str) -> Result<Option<UserSubAgent>, StoreError> {
        let inner = self.inner.lock().expect("用户子代理存储锁未被毒化");
        Ok(inner.get(&key(user_id, name)).cloned())
    }

    async fn create(
        &self,
        user_id: &str,
        name: &str,
        write: UserSubAgentWrite,
    ) -> Result<UserSubAgent, UserSubAgentStoreError> {
        let mut inner = self.inner.lock().expect("用户子代理存储锁未被毒化");
        let row_key = key(user_id, name);
        if inner.contains_key(&row_key) {
            return Err(UserSubAgentStoreError::Exists(name.to_owned()));
        }
        let record = row(user_id, name, write, now_rfc3339());
        inner.insert(row_key, record.clone());
        Ok(record)
    }

    async fn update(
        &self,
        user_id: &str,
        name: &str,
        write: UserSubAgentWrite,
        expected_version: &str,
    ) -> Result<UserSubAgent, UserSubAgentStoreError> {
        let mut inner = self.inner.lock().expect("用户子代理存储锁未被毒化");
        let row_key = key(user_id, name);
        let Some(existing) = inner.get(&row_key) else {
            return Err(UserSubAgentStoreError::NotFound(name.to_owned()));
        };
        if existing.version != expected_version {
            return Err(UserSubAgentStoreError::VersionConflict(name.to_owned()));
        }
        let record = row(user_id, name, write, now_rfc3339());
        inner.insert(row_key, record.clone());
        Ok(record)
    }

    async fn delete(
        &self,
        user_id: &str,
        name: &str,
        expected_version: Option<&str>,
    ) -> Result<bool, UserSubAgentStoreError> {
        let mut inner = self.inner.lock().expect("用户子代理存储锁未被毒化");
        let row_key = key(user_id, name);
        let Some(existing) = inner.get(&row_key) else {
            return Ok(false);
        };
        if let Some(expected) = expected_version
            && existing.version != expected
        {
            return Err(UserSubAgentStoreError::VersionConflict(name.to_owned()));
        }
        inner.remove(&row_key);
        Ok(true)
    }
}

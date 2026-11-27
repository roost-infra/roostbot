//! 用户中心存储的内存实现：契约测试与无数据库模式用。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use serde_json::Value;

use super::{ApiKeyRecord, TradingLevel, TradingPermissionRecord, UserRecord, UserStore};
use crate::StoreError;

#[derive(Debug, Default)]
pub struct MemoryUserStore {
    inner: Mutex<MemoryUsers>,
}

#[derive(Debug, Default)]
struct MemoryUsers {
    users: HashMap<String, UserRecord>,
    preferences: HashMap<String, Value>,
    api_keys: HashMap<(String, String), ApiKeyRecord>,
    trading: HashMap<String, TradingPermissionRecord>,
}

impl MemoryUserStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[async_trait]
impl UserStore for MemoryUserStore {
    async fn get_or_create(&self, user_id: &str) -> Result<UserRecord, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        if let Some(existing) = inner.users.get(user_id) {
            return Ok(existing.clone());
        }
        let now = now_rfc3339();
        let record = UserRecord {
            id: user_id.to_owned(),
            display_name: None,
            avatar_url: None,
            plan_tier: 0,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.users.insert(user_id.to_owned(), record.clone());
        Ok(record)
    }

    async fn get(&self, user_id: &str) -> Result<Option<UserRecord>, StoreError> {
        let inner = self.inner.lock().expect("用户存储锁未被毒化");
        Ok(inner.users.get(user_id).cloned())
    }

    async fn update_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<UserRecord, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        let record = inner
            .users
            .get_mut(user_id)
            .ok_or(StoreError::UserNotFound)?;
        if let Some(display_name) = display_name {
            record.display_name = Some(display_name.to_owned());
        }
        if let Some(avatar_url) = avatar_url {
            record.avatar_url = Some(avatar_url.to_owned());
        }
        record.updated_at = now_rfc3339();
        Ok(record.clone())
    }

    async fn set_plan_tier(&self, user_id: &str, plan_tier: u32) -> Result<UserRecord, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        let record = inner
            .users
            .get_mut(user_id)
            .ok_or(StoreError::UserNotFound)?;
        record.plan_tier = plan_tier;
        record.updated_at = now_rfc3339();
        Ok(record.clone())
    }

    async fn get_preferences(&self, user_id: &str) -> Result<Value, StoreError> {
        let inner = self.inner.lock().expect("用户存储锁未被毒化");
        Ok(inner
            .preferences
            .get(user_id)
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new())))
    }

    async fn merge_preferences(&self, user_id: &str, patch: &Value) -> Result<Value, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        if !inner.users.contains_key(user_id) {
            return Err(StoreError::UserNotFound);
        }
        let existing = inner
            .preferences
            .get(user_id)
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        let merged = super::merge_preference_patch(&existing, patch);
        inner.preferences.insert(user_id.to_owned(), merged.clone());
        Ok(merged)
    }

    async fn put_preferences(&self, user_id: &str, payload: &Value) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        if !inner.users.contains_key(user_id) {
            return Err(StoreError::UserNotFound);
        }
        inner
            .preferences
            .insert(user_id.to_owned(), payload.clone());
        Ok(())
    }

    async fn list_api_keys(&self, user_id: &str) -> Result<Vec<ApiKeyRecord>, StoreError> {
        let inner = self.inner.lock().expect("用户存储锁未被毒化");
        let mut keys: Vec<ApiKeyRecord> = inner
            .api_keys
            .iter()
            .filter(|((owner, _), _)| owner == user_id)
            .map(|(_, record)| record.clone())
            .collect();
        keys.sort_by(|left, right| left.provider.cmp(&right.provider));
        Ok(keys)
    }

    async fn put_api_key(
        &self,
        user_id: &str,
        provider: &str,
        _ciphertext: &[u8],
        fingerprint: &str,
    ) -> Result<ApiKeyRecord, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        if !inner.users.contains_key(user_id) {
            return Err(StoreError::UserNotFound);
        }
        let key = (user_id.to_owned(), provider.to_owned());
        // 覆盖写保留首次 created_at，与 Postgres 的 on conflict 语义一致。
        let record = inner
            .api_keys
            .get(&key)
            .cloned()
            .unwrap_or_else(|| ApiKeyRecord {
                provider: provider.to_owned(),
                fingerprint: fingerprint.to_owned(),
                created_at: now_rfc3339(),
            });
        let record = ApiKeyRecord {
            fingerprint: fingerprint.to_owned(),
            ..record
        };
        inner.api_keys.insert(key, record.clone());
        Ok(record)
    }

    async fn delete_api_key(&self, user_id: &str, provider: &str) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        Ok(inner
            .api_keys
            .remove(&(user_id.to_owned(), provider.to_owned()))
            .is_some())
    }

    async fn get_trading_permission(
        &self,
        user_id: &str,
    ) -> Result<TradingPermissionRecord, StoreError> {
        let inner = self.inner.lock().expect("用户存储锁未被毒化");
        Ok(inner.trading.get(user_id).cloned().unwrap_or_default())
    }

    async fn put_trading_permission(
        &self,
        user_id: &str,
        level: TradingLevel,
    ) -> Result<TradingPermissionRecord, StoreError> {
        let mut inner = self.inner.lock().expect("用户存储锁未被毒化");
        if !inner.users.contains_key(user_id) {
            return Err(StoreError::UserNotFound);
        }
        let record = TradingPermissionRecord {
            level,
            updated_at: Some(now_rfc3339()),
        };
        inner.trading.insert(user_id.to_owned(), record.clone());
        Ok(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_get_or_create_is_idempotent() {
        let store = MemoryUserStore::new();
        let first = store.get_or_create("u1").await.expect("建用户");
        let second = store.get_or_create("u1").await.expect("再取");
        assert_eq!(first, second);
        assert_eq!(first.plan_tier, 0);
    }

    #[tokio::test]
    async fn memory_profile_update_keeps_other_fields() {
        let store = MemoryUserStore::new();
        store.get_or_create("u1").await.expect("建用户");
        store
            .update_profile("u1", Some("Ada"), Some("https://example.com/a.png"))
            .await
            .expect("更新资料");
        let updated = store
            .update_profile("u1", Some("Ada Lovelace"), None)
            .await
            .expect("再更新");
        assert_eq!(updated.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(
            updated.avatar_url.as_deref(),
            Some("https://example.com/a.png")
        );
    }

    #[tokio::test]
    async fn memory_preferences_are_per_user() {
        let store = MemoryUserStore::new();
        store.get_or_create("u1").await.expect("建 u1");
        store.get_or_create("u2").await.expect("建 u2");
        store
            .put_preferences("u1", &serde_json::json!({"theme": "dark"}))
            .await
            .expect("写偏好");
        assert_eq!(
            store.get_preferences("u1").await.expect("读偏好"),
            serde_json::json!({"theme": "dark"})
        );
        assert_eq!(
            store.get_preferences("u2").await.expect("读 u2"),
            serde_json::json!({})
        );
    }

    #[tokio::test]
    async fn memory_api_key_record_has_no_secret() {
        let store = MemoryUserStore::new();
        store.get_or_create("u1").await.expect("建用户");
        let record = store
            .put_api_key("u1", "openai", b"v0:not-the-plaintext", "deadbeefdeadbeef")
            .await
            .expect("写 key");
        assert_eq!(record.fingerprint, "deadbeefdeadbeef");
        assert!(!format!("{record:?}").contains("plaintext"));
        assert!(store.delete_api_key("u1", "openai").await.expect("删 key"));
        assert!(
            !store
                .delete_api_key("u1", "openai")
                .await
                .expect("再删 key")
        );
    }

    #[tokio::test]
    async fn memory_trading_permission_defaults_to_none() {
        let store = MemoryUserStore::new();
        store.get_or_create("u1").await.expect("建用户");
        let default = store.get_trading_permission("u1").await.expect("读权限");
        assert_eq!(default.level, TradingLevel::None);
        assert!(default.updated_at.is_none());

        let written = store
            .put_trading_permission("u1", TradingLevel::Read)
            .await
            .expect("写权限");
        assert_eq!(written.level, TradingLevel::Read);
        assert_eq!(written.level.as_str(), "read");
    }
}

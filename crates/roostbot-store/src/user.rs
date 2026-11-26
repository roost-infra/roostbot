//! 用户中心存储：资料、偏好、BYOK 密钥、交易权限。
//!
//! 形状照 [`crate::ThreadStore`]：只读写事实，不关心 HTTP，也不关心密钥怎么封装。
//! 选择逻辑在 `AppState`：有 `DATABASE_URL` 走 [`PgUserStore`]，否则走
//! [`MemoryUserStore`]，契约测试全部离网。
//!
//! **明文密钥不进入这一层**：API 层先封装（见 `roostbot_api::secrets`），
//! 这里只接收 `ciphertext` 与 `fingerprint`，读回来的 [`ApiKeyRecord`] 也只有指纹。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_db::{
    ApiKeyRepo, ApiKeyRow, PreferencesRepo, TradingPermissionRepo, TradingPermissionRow, UserRepo,
    UserRow,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

use crate::StoreError;

/// 用户资料。时间是 RFC 3339（毫秒精度，UTC `Z`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRecord {
    pub id: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub plan_tier: u32,
    pub created_at: String,
    pub updated_at: String,
}

/// 可以安全回显的 API key 元数据：**没有明文，也没有密文**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeyRecord {
    pub provider: String,
    pub fingerprint: String,
    pub created_at: String,
}

/// 交易权限等级。值域由迁移里的 check 与这里的 enum 双重约束。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradingLevel {
    /// 不能交易；默认值。
    #[default]
    None,
    /// 只能读持仓 / 行情。
    Read,
    /// 可以下单（仍受审批闸门约束，交易域接进来后再收紧）。
    Trade,
}

impl TradingLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Trade => "trade",
        }
    }

    /// 宽松解析：未知值返回 `None`，由 API 层翻译成 400。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "none" => Some(Self::None),
            "read" => Some(Self::Read),
            "trade" => Some(Self::Trade),
            _ => None,
        }
    }
}

impl std::fmt::Display for TradingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradingPermissionRecord {
    pub level: TradingLevel,
    /// `None` = 从未写过（默认 `none`）。
    pub updated_at: Option<String>,
}

impl Default for TradingPermissionRecord {
    fn default() -> Self {
        Self {
            level: TradingLevel::None,
            updated_at: None,
        }
    }
}

/// 用户中心存储接口。
///
/// 写方法假定用户已存在（`get_or_create` 负责首访建行）；不存在时 Postgres
/// 由外键拒绝，内存实现返回 [`StoreError::UserNotFound`]。
#[async_trait]
pub trait UserStore: Send + Sync + std::fmt::Debug {
    /// 幂等取或建：GET `/me` 的首访语义。tier 默认 0。
    async fn get_or_create(&self, user_id: &str) -> Result<UserRecord, StoreError>;

    /// 只读查询；不存在返回 `None`（`plan_tier` 查不到按 0，不隐式建行）。
    async fn get(&self, user_id: &str) -> Result<Option<UserRecord>, StoreError>;

    /// 部分更新资料：`None` = 该字段不动。
    async fn update_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<UserRecord, StoreError>;

    /// 改套餐等级。本批没有 HTTP 入口，订阅 webhook / 运维脚本用。
    async fn set_plan_tier(&self, user_id: &str, plan_tier: u32) -> Result<UserRecord, StoreError>;

    /// 没有行时返回 `{}`（新用户读到空偏好，而不是 404）。
    async fn get_preferences(&self, user_id: &str) -> Result<Value, StoreError>;

    /// 整对象替换（PUT 语义）。
    async fn put_preferences(&self, user_id: &str, payload: &Value) -> Result<(), StoreError>;

    async fn list_api_keys(&self, user_id: &str) -> Result<Vec<ApiKeyRecord>, StoreError>;

    /// 写入封装后的密钥。同一 `(user_id, provider)` 覆盖，`created_at` 保留首次时间。
    async fn put_api_key(
        &self,
        user_id: &str,
        provider: &str,
        ciphertext: &[u8],
        fingerprint: &str,
    ) -> Result<ApiKeyRecord, StoreError>;

    /// `true` = 真删掉了一行。
    async fn delete_api_key(&self, user_id: &str, provider: &str) -> Result<bool, StoreError>;

    async fn get_trading_permission(
        &self,
        user_id: &str,
    ) -> Result<TradingPermissionRecord, StoreError>;

    async fn put_trading_permission(
        &self,
        user_id: &str,
        level: TradingLevel,
    ) -> Result<TradingPermissionRecord, StoreError>;
}

// ---------------------------------------------------------------- 内存实现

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

// ---------------------------------------------------------------- Postgres

#[derive(Debug, Clone)]
pub struct PgUserStore {
    pool: PgPool,
}

impl PgUserStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn fmt_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn db_error(err: &sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(database) = err
        && database.code().as_deref() == Some("23503")
    {
        // users 外键：调用方没先 get_or_create。
        return StoreError::UserNotFound;
    }
    StoreError::Unavailable(err.to_string())
}

fn user_record(row: UserRow) -> UserRecord {
    UserRecord {
        id: row.id,
        display_name: row.display_name,
        avatar_url: row.avatar_url,
        plan_tier: u32::try_from(row.plan_tier).unwrap_or(0),
        created_at: fmt_time(row.created_at),
        updated_at: fmt_time(row.updated_at),
    }
}

fn api_key_record(row: ApiKeyRow) -> ApiKeyRecord {
    ApiKeyRecord {
        provider: row.provider,
        fingerprint: row.fingerprint,
        created_at: fmt_time(row.created_at),
    }
}

fn trading_record(row: &TradingPermissionRow) -> TradingPermissionRecord {
    TradingPermissionRecord {
        level: TradingLevel::parse(&row.level).unwrap_or_default(),
        updated_at: Some(fmt_time(row.updated_at)),
    }
}

#[async_trait]
impl UserStore for PgUserStore {
    async fn get_or_create(&self, user_id: &str) -> Result<UserRecord, StoreError> {
        UserRepo::get_or_create(&self.pool, user_id)
            .await
            .map(user_record)
            .map_err(|err| db_error(&err))
    }

    async fn get(&self, user_id: &str) -> Result<Option<UserRecord>, StoreError> {
        UserRepo::get(&self.pool, user_id)
            .await
            .map(|row| row.map(user_record))
            .map_err(|err| db_error(&err))
    }

    async fn update_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<UserRecord, StoreError> {
        UserRepo::update_profile(&self.pool, user_id, display_name, avatar_url)
            .await
            .map_err(|err| db_error(&err))?
            .map(user_record)
            .ok_or(StoreError::UserNotFound)
    }

    async fn set_plan_tier(&self, user_id: &str, plan_tier: u32) -> Result<UserRecord, StoreError> {
        let plan_tier = i32::try_from(plan_tier)
            .map_err(|_| StoreError::Unavailable("套餐等级超出 integer 范围".to_owned()))?;
        UserRepo::set_plan_tier(&self.pool, user_id, plan_tier)
            .await
            .map_err(|err| db_error(&err))?
            .map(user_record)
            .ok_or(StoreError::UserNotFound)
    }

    async fn get_preferences(&self, user_id: &str) -> Result<Value, StoreError> {
        Ok(PreferencesRepo::get(&self.pool, user_id)
            .await
            .map_err(|err| db_error(&err))?
            .unwrap_or_else(|| Value::Object(serde_json::Map::new())))
    }

    async fn put_preferences(&self, user_id: &str, payload: &Value) -> Result<(), StoreError> {
        PreferencesRepo::put(&self.pool, user_id, payload)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn list_api_keys(&self, user_id: &str) -> Result<Vec<ApiKeyRecord>, StoreError> {
        ApiKeyRepo::list(&self.pool, user_id)
            .await
            .map(|rows| rows.into_iter().map(api_key_record).collect())
            .map_err(|err| db_error(&err))
    }

    async fn put_api_key(
        &self,
        user_id: &str,
        provider: &str,
        ciphertext: &[u8],
        fingerprint: &str,
    ) -> Result<ApiKeyRecord, StoreError> {
        ApiKeyRepo::put(&self.pool, user_id, provider, ciphertext, fingerprint)
            .await
            .map(api_key_record)
            .map_err(|err| db_error(&err))
    }

    async fn delete_api_key(&self, user_id: &str, provider: &str) -> Result<bool, StoreError> {
        ApiKeyRepo::delete(&self.pool, user_id, provider)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn get_trading_permission(
        &self,
        user_id: &str,
    ) -> Result<TradingPermissionRecord, StoreError> {
        Ok(TradingPermissionRepo::get(&self.pool, user_id)
            .await
            .map_err(|err| db_error(&err))?
            .map_or_else(TradingPermissionRecord::default, |row| trading_record(&row)))
    }

    async fn put_trading_permission(
        &self,
        user_id: &str,
        level: TradingLevel,
    ) -> Result<TradingPermissionRecord, StoreError> {
        TradingPermissionRepo::put(&self.pool, user_id, level.as_str())
            .await
            .map(|row| trading_record(&row))
            .map_err(|err| db_error(&err))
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

//! 用户中心存储的 Postgres 实现。

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_db::{
    ApiKeyRepo, ApiKeyRow, PreferencesRepo, TradingPermissionRepo, TradingPermissionRow, UserRepo,
    UserRow,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{ApiKeyRecord, TradingLevel, TradingPermissionRecord, UserRecord, UserStore};
use crate::StoreError;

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

    async fn merge_preferences(&self, user_id: &str, patch: &Value) -> Result<Value, StoreError> {
        PreferencesRepo::merge(&self.pool, user_id, patch)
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

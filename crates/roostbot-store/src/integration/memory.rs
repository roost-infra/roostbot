//! 集成账号存储的内存实现：契约测试与无数据库模式用。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use uuid::Uuid;

use super::{
    IntegrationAccount, IntegrationStore, IntegrationStoreError, NewIntegrationAccount,
    UpstreamCooldown, merge_app_meta,
};

#[derive(Debug, Default)]
pub struct MemoryIntegrationStore {
    inner: Mutex<MemoryIntegrations>,
}

#[derive(Debug, Default)]
struct MemoryIntegrations {
    /// 保持插入顺序，方便测试断言"删除后少一条"。
    accounts: Vec<IntegrationAccount>,
    cooldowns: HashMap<String, UpstreamCooldown>,
}

impl MemoryIntegrationStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl IntegrationStore for MemoryIntegrationStore {
    async fn list(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Vec<IntegrationAccount>, IntegrationStoreError> {
        let inner = self.inner.lock().expect("集成账号锁未被毒化");
        Ok(inner
            .accounts
            .iter()
            .filter(|account| account.user_id == user_id && account.provider == provider)
            .cloned()
            .collect())
    }

    async fn get(
        &self,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<Option<IntegrationAccount>, IntegrationStoreError> {
        let inner = self.inner.lock().expect("集成账号锁未被毒化");
        Ok(inner
            .accounts
            .iter()
            .find(|account| {
                account.user_id == user_id
                    && account.provider == provider
                    && account.account_ref == account_ref
            })
            .cloned())
    }

    async fn upsert(
        &self,
        account: NewIntegrationAccount,
    ) -> Result<IntegrationAccount, IntegrationStoreError> {
        let mut inner = self.inner.lock().expect("集成账号锁未被毒化");
        let now = Utc::now();
        if let Some(existing) = inner.accounts.iter_mut().find(|existing| {
            existing.user_id == account.user_id
                && existing.provider == account.provider
                && existing.account_ref == account.account_ref
        }) {
            existing.ciphertext = account.ciphertext;
            existing.fingerprint = account.fingerprint;
            existing.status = account.status;
            existing.meta = account.meta;
            existing.expires_at = account.expires_at;
            existing.updated_at = now;
            return Ok(existing.clone());
        }
        let record = IntegrationAccount {
            id: Uuid::now_v7(),
            user_id: account.user_id,
            provider: account.provider,
            account_ref: account.account_ref,
            ciphertext: account.ciphertext,
            fingerprint: account.fingerprint,
            status: account.status,
            meta: account.meta,
            expires_at: account.expires_at,
            created_at: now,
            updated_at: now,
        };
        inner.accounts.push(record.clone());
        Ok(record)
    }

    async fn upsert_app_connection(
        &self,
        account: NewIntegrationAccount,
        add_repo: Option<&str>,
    ) -> Result<IntegrationAccount, IntegrationStoreError> {
        let mut inner = self.inner.lock().expect("集成账号锁未被毒化");
        let now = Utc::now();
        if let Some(existing) = inner.accounts.iter_mut().find(|existing| {
            existing.user_id == account.user_id
                && existing.provider == account.provider
                && existing.account_ref == account.account_ref
        }) {
            let meta = merge_app_meta(Some(&existing.meta), &account.meta, add_repo);
            existing.ciphertext = account.ciphertext;
            existing.fingerprint = account.fingerprint;
            existing.status = account.status;
            existing.meta = meta;
            existing.expires_at = account.expires_at;
            existing.updated_at = now;
            return Ok(existing.clone());
        }
        let record = IntegrationAccount {
            id: Uuid::now_v7(),
            user_id: account.user_id,
            provider: account.provider,
            account_ref: account.account_ref,
            ciphertext: account.ciphertext,
            fingerprint: account.fingerprint,
            status: account.status,
            meta: merge_app_meta(None, &account.meta, add_repo),
            expires_at: account.expires_at,
            created_at: now,
            updated_at: now,
        };
        inner.accounts.push(record.clone());
        Ok(record)
    }

    async fn delete(
        &self,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<bool, IntegrationStoreError> {
        let mut inner = self.inner.lock().expect("集成账号锁未被毒化");
        let before = inner.accounts.len();
        inner.accounts.retain(|account| {
            !(account.user_id == user_id
                && account.provider == provider
                && account.account_ref == account_ref)
        });
        Ok(inner.accounts.len() != before)
    }

    async fn delete_provider(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<u64, IntegrationStoreError> {
        let mut inner = self.inner.lock().expect("集成账号锁未被毒化");
        let before = inner.accounts.len();
        inner
            .accounts
            .retain(|account| !(account.user_id == user_id && account.provider == provider));
        Ok(u64::try_from(before - inner.accounts.len()).unwrap_or(u64::MAX))
    }

    async fn cooldown(
        &self,
        provider: &str,
    ) -> Result<Option<UpstreamCooldown>, IntegrationStoreError> {
        let inner = self.inner.lock().expect("集成账号锁未被毒化");
        Ok(inner.cooldowns.get(provider).cloned())
    }

    async fn set_cooldown(&self, cooldown: UpstreamCooldown) -> Result<(), IntegrationStoreError> {
        let mut inner = self.inner.lock().expect("集成账号锁未被毒化");
        inner.cooldowns.insert(cooldown.provider.clone(), cooldown);
        Ok(())
    }
}

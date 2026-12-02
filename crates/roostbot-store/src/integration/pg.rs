//! 集成账号存储的 Postgres 实现：账号落库，上游退避窗口留在进程内。
//!
//! 退避窗口不落库是有意的：它是"本实例最近被上游 429 到什么时候"的观察，
//! 不是跨实例共享的全局事实（与 `PgMarketStore` 的 `health` 同一语义）。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_db::{IntegrationAccountRow, IntegrationRepo, NewIntegrationAccountRow};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    IntegrationAccount, IntegrationStore, IntegrationStoreError, NewIntegrationAccount,
    UpstreamCooldown, merge_app_meta,
};

#[derive(Debug)]
pub struct PgIntegrationStore {
    pool: PgPool,
    cooldowns: Mutex<HashMap<String, UpstreamCooldown>>,
}

impl PgIntegrationStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            cooldowns: Mutex::new(HashMap::new()),
        }
    }
}

fn db_error(err: &sqlx::Error) -> IntegrationStoreError {
    IntegrationStoreError::Unavailable(err.to_string())
}

fn account_from_row(row: IntegrationAccountRow) -> IntegrationAccount {
    IntegrationAccount {
        id: row.id,
        user_id: row.user_id,
        provider: row.provider,
        account_ref: row.account_ref,
        ciphertext: row.ciphertext,
        fingerprint: row.fingerprint,
        status: row.status,
        meta: row.meta,
        expires_at: row.expires_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[async_trait]
impl IntegrationStore for PgIntegrationStore {
    async fn list(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Vec<IntegrationAccount>, IntegrationStoreError> {
        let rows = IntegrationRepo::list(&self.pool, user_id, provider)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(account_from_row).collect())
    }

    async fn get(
        &self,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<Option<IntegrationAccount>, IntegrationStoreError> {
        let row = IntegrationRepo::get(&self.pool, user_id, provider, account_ref)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(row.map(account_from_row))
    }

    async fn upsert(
        &self,
        account: NewIntegrationAccount,
    ) -> Result<IntegrationAccount, IntegrationStoreError> {
        let row = NewIntegrationAccountRow {
            id: Uuid::now_v7(),
            user_id: account.user_id,
            provider: account.provider,
            account_ref: account.account_ref,
            ciphertext: account.ciphertext,
            fingerprint: account.fingerprint,
            status: account.status,
            meta: account.meta,
            expires_at: account.expires_at,
        };
        IntegrationRepo::upsert(&self.pool, &row)
            .await
            .map(account_from_row)
            .map_err(|err| db_error(&err))
    }

    async fn upsert_app_connection(
        &self,
        account: NewIntegrationAccount,
        add_repo: Option<&str>,
    ) -> Result<IntegrationAccount, IntegrationStoreError> {
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        // 同一 (user, provider, account_ref) 的"读范围 → 合并 → 写"必须串行化：
        // 行锁在"行还不存在"的首写竞争下不够用，所以先拿咨询锁。
        let lock_key = format!(
            "{}:{}:{}",
            account.user_id, account.provider, account.account_ref
        );
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?;
        let existing = IntegrationRepo::get_for_update(
            &mut tx,
            &account.user_id,
            &account.provider,
            &account.account_ref,
        )
        .await
        .map_err(|err| db_error(&err))?;
        let meta = merge_app_meta(
            existing.as_ref().map(|row| &row.meta),
            &account.meta,
            add_repo,
        );
        let row = NewIntegrationAccountRow {
            id: Uuid::now_v7(),
            user_id: account.user_id,
            provider: account.provider,
            account_ref: account.account_ref,
            ciphertext: account.ciphertext,
            fingerprint: account.fingerprint,
            status: account.status,
            meta,
            expires_at: account.expires_at,
        };
        let row = IntegrationRepo::upsert(&mut *tx, &row)
            .await
            .map_err(|err| db_error(&err))?;
        tx.commit().await.map_err(|err| db_error(&err))?;
        Ok(account_from_row(row))
    }

    async fn delete(
        &self,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<bool, IntegrationStoreError> {
        IntegrationRepo::delete(&self.pool, user_id, provider, account_ref)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn delete_provider(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<u64, IntegrationStoreError> {
        IntegrationRepo::delete_provider(&self.pool, user_id, provider)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn cooldown(
        &self,
        provider: &str,
    ) -> Result<Option<UpstreamCooldown>, IntegrationStoreError> {
        Ok(self
            .cooldowns
            .lock()
            .expect("集成退避锁未被毒化")
            .get(provider)
            .cloned())
    }

    async fn set_cooldown(&self, cooldown: UpstreamCooldown) -> Result<(), IntegrationStoreError> {
        self.cooldowns
            .lock()
            .expect("集成退避锁未被毒化")
            .insert(cooldown.provider.clone(), cooldown);
        Ok(())
    }
}

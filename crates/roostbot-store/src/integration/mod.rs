//! 外部账号集成的凭据存储（批次 12a，迁移 `0017_integration_accounts.sql`）。
//!
//! 微信 / OAuth / 连接应用共用一张 `integration_accounts`：
//! - `provider` 是集成标识（`wechat`、`oauth:codex`、`oauth:claude`、
//!   `connected-apps`、`connected-apps-key`）；
//! - `account_ref` 是**上游账号的稳定引用**（微信 openid、OAuth 账号 id、
//!   连接应用的 account id），可以直接回显；外部凭据只以 `ciphertext` 存在，
//!   响应只给 `account_ref` 与 `status`；
//! - `status = 'pending'` 是流程中的临时行（扫码 ticket / device flow /
//!   Claude PKCE 的 state 与 verifier），在流程完成或过期后删除。
//!
//! 这一层**不做加密**：调用方先用 `SecretBox` 封装，只把 `ciphertext` 与
//! `fingerprint` 交过来；读回来的记录也只会被需要重放凭据的流程解封
//! （device flow 的 `device_code`）。
//!
//! `upstream cooldown` 存在这里而不是 `market_cache`：每个 provider 的
//! `Retry-After` 是"本实例最近被上游限流"的观察，与行情代理层同一语义，
//! 内存实现与 Postgres 实现都留在进程内（不跨实例共享）。

pub mod memory;
pub mod pg;

pub use memory::MemoryIntegrationStore;
pub use pg::PgIntegrationStore;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// 一条集成账号。外部凭据只在 `ciphertext` 里，`Debug` 不打印它。
#[derive(Clone, PartialEq)]
pub struct IntegrationAccount {
    pub id: Uuid,
    pub user_id: String,
    /// 集成标识（含子 provider 时用 `oauth:codex` 这种形式）。
    pub provider: String,
    /// 上游账号引用：**可以回显**，不是凭据。
    pub account_ref: String,
    /// `SecretBox::seal` 的输出；明文永不入库。
    pub ciphertext: Vec<u8>,
    /// 明文的截断 SHA-256，用于"有这把凭据"的判定。
    pub fingerprint: String,
    /// `pending` / `connected` / `needs_reauth` / `expired`。
    pub status: String,
    /// 非机密的流程元数据（slug / alias / interval / next_poll_at / state）。
    pub meta: Value,
    /// 流程或凭据的过期时刻（`pending` 行必须看它）。
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for IntegrationAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntegrationAccount")
            .field("id", &self.id)
            .field("user_id", &self.user_id)
            .field("provider", &self.provider)
            .field("account_ref", &self.account_ref)
            .field("ciphertext", &"<redacted>")
            .field("fingerprint", &self.fingerprint)
            .field("status", &self.status)
            .field("meta", &self.meta)
            .field("expires_at", &self.expires_at)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 写入一条账号（按 `(user_id, provider, account_ref)` upsert）。
#[derive(Clone)]
pub struct NewIntegrationAccount {
    pub user_id: String,
    pub provider: String,
    pub account_ref: String,
    pub ciphertext: Vec<u8>,
    pub fingerprint: String,
    pub status: String,
    pub meta: Value,
    pub expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for NewIntegrationAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewIntegrationAccount")
            .field("user_id", &self.user_id)
            .field("provider", &self.provider)
            .field("account_ref", &self.account_ref)
            .field("ciphertext", &"<redacted>")
            .field("fingerprint", &self.fingerprint)
            .field("status", &self.status)
            .field("meta", &self.meta)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// 本实例观察到的上游退避窗口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamCooldown {
    pub provider: String,
    /// 窗口截止；在此之前不再打上游。
    pub until: DateTime<Utc>,
    /// 上游 `Retry-After` 的原始秒数。
    pub retry_after_secs: u64,
}

#[derive(Debug, Error)]
pub enum IntegrationStoreError {
    #[error("集成账号存储不可用: {0}")]
    Unavailable(String),
}

/// 集成账号存储接口。实现见 [`MemoryIntegrationStore`] 与 [`PgIntegrationStore`]。
#[async_trait]
pub trait IntegrationStore: Send + Sync + std::fmt::Debug {
    /// 某个用户某个 provider 下的全部账号（含 `pending` 流程行）。
    async fn list(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Vec<IntegrationAccount>, IntegrationStoreError>;

    /// 按 `(user_id, provider, account_ref)` 取一条。
    async fn get(
        &self,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<Option<IntegrationAccount>, IntegrationStoreError>;

    /// 覆盖写入（同一个键只保留最新一份，`created_at` 不变）。
    async fn upsert(
        &self,
        account: NewIntegrationAccount,
    ) -> Result<IntegrationAccount, IntegrationStoreError>;

    /// 删一条；返回是否真的删到了。
    async fn delete(
        &self,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<bool, IntegrationStoreError>;

    /// 删某用户某 provider 的全部行（解绑 / 断开连接）；返回删除行数。
    async fn delete_provider(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<u64, IntegrationStoreError>;

    /// 当前退避窗口；`None` = 最近没有 429。
    async fn cooldown(
        &self,
        provider: &str,
    ) -> Result<Option<UpstreamCooldown>, IntegrationStoreError>;

    /// 记一次上游 429 的 `Retry-After`。
    async fn set_cooldown(&self, cooldown: UpstreamCooldown) -> Result<(), IntegrationStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> NewIntegrationAccount {
        NewIntegrationAccount {
            user_id: "user-a".to_owned(),
            provider: "wechat".to_owned(),
            account_ref: "wx-1".to_owned(),
            ciphertext: b"v0:c2VjcmV0".to_vec(),
            fingerprint: "sha256:abcd".to_owned(),
            status: "connected".to_owned(),
            meta: serde_json::json!({ "slug": "github" }),
            expires_at: None,
        }
    }

    #[test]
    fn debug_never_prints_ciphertext() {
        let account = account();
        let debug = format!("{account:?}");
        assert!(!debug.contains("v0:c2VjcmV0"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn memory_upsert_replaces_by_key() {
        let runtime = tokio::runtime::Runtime::new().expect("构造测试运行时");
        runtime.block_on(async {
            let store = MemoryIntegrationStore::new();
            let first = store.upsert(account()).await.expect("写入");
            assert_eq!(first.account_ref, "wx-1");

            let mut second = account();
            second.status = "needs_reauth".to_owned();
            let second = store.upsert(second).await.expect("覆盖写入");
            assert_eq!(second.id, first.id, "upsert 不能换 id");
            assert_eq!(second.status, "needs_reauth");

            let list = store.list("user-a", "wechat").await.expect("列表");
            assert_eq!(list.len(), 1);
            assert!(
                store
                    .delete("user-a", "wechat", "wx-1")
                    .await
                    .expect("删除")
            );
            assert!(
                !store
                    .delete("user-a", "wechat", "wx-1")
                    .await
                    .expect("重复删除")
            );
        });
    }
}

//! 用户中心存储：资料、偏好、BYOK 密钥、交易权限。
//!
//! 形状照 [`crate::ThreadStore`]：只读写事实，不关心 HTTP，也不关心密钥怎么封装。
//! 选择逻辑在 `AppState`：有 `DATABASE_URL` 走 [`PgUserStore`]，否则走
//! [`MemoryUserStore`]，契约测试全部离网。
//!
//! **明文密钥不进入这一层**：API 层先封装（见 `roostbot_api::secrets`），
//! 这里只接收 `ciphertext` 与 `fingerprint`，读回来的 [`ApiKeyRecord`] 也只有指纹。

pub mod memory;
pub mod pg;

pub use memory::MemoryUserStore;
pub use pg::PgUserStore;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

    /// 整对象替换（PUT 语义）。仅测试/迁移用；HTTP 面走 [`Self::merge_preferences`]。
    async fn put_preferences(&self, user_id: &str, payload: &Value) -> Result<(), StoreError>;

    /// 合并写入（HTTP `PUT /users/me/preferences` 的语义），返回合并后的全量。
    ///
    /// 规则与前端 `useUpdatePreferences` 的本地镜像一致：
    /// - `null` 删除该键（任意深度，只要出现在 patch 里）；
    /// - `model_preference` **递归**合并（它的 `profiles` 按模型名分桶）；
    /// - 其余对象**浅合并**一层（`other_preference` 的兄弟键因此保留，
    ///   而它内部的 `dashboard` 值整体替换）；
    /// - 非对象值直接替换。
    async fn merge_preferences(&self, user_id: &str, patch: &Value) -> Result<Value, StoreError>;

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

/// 合并一份偏好 patch。实现只有一份（`roostbot-db` 的 `merge_payload`），
/// PG / 内存两套 store 都调它——"本地能存、线上丢键"不该靠两套代码对拍发现。
pub use roostbot_db::repo::users::merge_payload as merge_preference_patch;

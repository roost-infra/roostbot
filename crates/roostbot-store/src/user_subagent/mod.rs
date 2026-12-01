//! 用户级子代理模版（issue #315，迁移 `0092_user_subagents.sql`）。
//!
//! `/api/v1/subagents` 的真相分两层：
//!
//! - **base**：builtin 角色目录（`assets/subagent-roles/catalog.json`，编进二进制，
//!   不落库；deployment / plugin base 是 P2）。它们由 [`crate::subagent`] 之外的
//!   `roostbot-api::subagent_roles` 读取；
//! - **user row**：这张表。`kind = custom` 是用户新建的完整定义，
//!   `kind = override` 只覆盖某个 base 的部分字段（`base_key` 指向它）。
//!
//! 存储层不解释 `fields` 的语义（那是 API 的 merge 逻辑），只保证：
//!
//! 1. `(user_id, name)` 唯一——同一用户不能有两份同名模版；
//! 2. `version` 是**调用方算好的**不透明令牌，写入时做 CAS：
//!    `create` 必须不存在，`update` 必须版本一致。并发冲突在 SQL 里变成 0 行
//!    受影响，不是"先查再写"（AGENTS.md 第 4 条）；
//! 3. 归属过滤在查询里（`user_id`），跨用户读不到彼此的行。

pub mod memory;
pub mod pg;

pub use memory::MemoryUserSubAgentStore;
pub use pg::PgUserSubAgentStore;

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;

use crate::StoreError;

/// 用户层模版的两种形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserSubAgentKind {
    /// 用户新建的完整定义。
    Custom,
    /// 覆盖某个 base 的部分字段。
    Override,
}

impl UserSubAgentKind {
    /// 数据库里的取值。改动即迁移变更。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Override => "override",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "custom" => Some(Self::Custom),
            "override" => Some(Self::Override),
            _ => None,
        }
    }
}

/// 一行用户模版。`fields` 是 JSON 对象；`version` 由 API 计算（base 内容 hash +
/// 有效字段），存储层只做字节级比较。
#[derive(Debug, Clone, PartialEq)]
pub struct UserSubAgent {
    pub user_id: String,
    pub name: String,
    pub kind: UserSubAgentKind,
    /// `override` 的 base 名；`custom` 为 `None`。
    pub base_key: Option<String>,
    pub fields: Value,
    pub instructions: String,
    pub roles: Vec<String>,
    pub version: String,
    /// `user` / `agent`（P1 文件层会写 `agent`）；未知来源为 `None`。
    pub updated_by: Option<String>,
    pub updated_thread_id: Option<String>,
    /// RFC 3339（毫秒精度，UTC `Z`）。
    pub updated_at: String,
}

/// 写入用的行（`version` 已由调用方计算）。
#[derive(Debug, Clone)]
pub struct UserSubAgentWrite {
    pub kind: UserSubAgentKind,
    pub base_key: Option<String>,
    pub fields: Value,
    pub instructions: String,
    pub roles: Vec<String>,
    pub version: String,
    pub updated_by: Option<String>,
    pub updated_thread_id: Option<String>,
}

#[derive(Debug, Error)]
pub enum UserSubAgentStoreError {
    /// `create` 时同名行已存在（含并发插入）。
    #[error("子代理模版已存在: {0}")]
    Exists(String),
    /// `update` / `delete` 时行不存在。
    #[error("未知的子代理模版: {0}")]
    NotFound(String),
    /// `update` / `delete` 的 `version` 与当前行不一致。
    #[error("子代理模版版本冲突: {0}")]
    VersionConflict(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[async_trait]
pub trait UserSubAgentStore: Send + Sync + std::fmt::Debug {
    /// 某个用户的全部模版行，按名字排序（大小写不敏感）。
    async fn list(&self, user_id: &str) -> Result<Vec<UserSubAgent>, StoreError>;

    /// 按名字取（大小写不敏感）。不存在返回 `None`。
    async fn get(&self, user_id: &str, name: &str) -> Result<Option<UserSubAgent>, StoreError>;

    /// 新建：同名已存在 → [`UserSubAgentStoreError::Exists`]。
    async fn create(
        &self,
        user_id: &str,
        name: &str,
        write: UserSubAgentWrite,
    ) -> Result<UserSubAgent, UserSubAgentStoreError>;

    /// 更新：行不存在 → `NotFound`；`version` 不一致 → `VersionConflict`。
    async fn update(
        &self,
        user_id: &str,
        name: &str,
        write: UserSubAgentWrite,
        expected_version: &str,
    ) -> Result<UserSubAgent, UserSubAgentStoreError>;

    /// 删除。`false` = 本来就没有。给了 `expected_version` 就做 CAS。
    async fn delete(
        &self,
        user_id: &str,
        name: &str,
        expected_version: Option<&str>,
    ) -> Result<bool, UserSubAgentStoreError>;
}

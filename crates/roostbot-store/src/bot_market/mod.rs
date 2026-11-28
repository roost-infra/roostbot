//! 内置 Bot 市场的**安装 journal**：模板只活在二进制里，这里只存"谁装过"。
//!
//! 目录（71 个模板）由 `roostbot-api::bot_market::Catalog` 解析，商品本身不落库；
//! 一次安装的产物是用户工作区里的一条 bot，journal 只是历史：哪个模板、哪个版本、
//! 装进哪间工作区、生成了哪条 bot。因此这里的 trait 只有 4 个读/写动作，
//! 没有 update / delete——**删除 bot 不等于删除安装历史**。
//!
//! 归属过滤（`user_id`）在存储层做，API 不需要拼"只看自己"的条件。
//! 两套实现：内存（契约测试 / 无数据库模式）与 Postgres（迁移 `0043`）。

pub mod memory;
pub mod pg;

pub use memory::MemoryBotMarketStore;
pub use pg::PgBotMarketStore;

use std::collections::HashSet;

use async_trait::async_trait;
use uuid::Uuid;

use crate::StoreError;

/// 一行安装记录。`id` 即 API 的 `install_id`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotMarketInstall {
    pub id: Uuid,
    pub user_id: String,
    /// 目录里的模板 slug（不是 bot 行）。
    pub slug: String,
    /// 安装时目录里的模板版本；之后目录升级不回写历史。
    pub version: String,
    pub workspace_id: Uuid,
    /// 安装复制出来的 bot（可能已被用户软删；API 读的时候过滤）。
    pub bot_id: Uuid,
    /// RFC 3339（UTC，毫秒精度），与其它存储一致。
    pub created_at: String,
}

/// 追加一条安装记录。`id` 由调用方生成（返回给客户端的就是它）。
#[derive(Debug, Clone)]
pub struct NewBotMarketInstall {
    pub id: Uuid,
    pub user_id: String,
    pub slug: String,
    pub version: String,
    pub workspace_id: Uuid,
    pub bot_id: Uuid,
}

#[async_trait]
pub trait BotMarketStore: Send + Sync + std::fmt::Debug {
    /// 追加一行；同一 `id` 重复写入 → [`StoreError::Conflict`]。
    async fn insert(&self, install: NewBotMarketInstall) -> Result<BotMarketInstall, StoreError>;

    /// 这个用户的全部安装，`created_at desc`（同刻按 id 倒序兜底）。
    async fn list(&self, user_id: &str) -> Result<Vec<BotMarketInstall>, StoreError>;

    /// 这个用户装过的模板 slug（去重）。列表页标 `installed` 用。
    async fn installed_slugs(&self, user_id: &str) -> Result<HashSet<String>, StoreError>;

    /// 这个用户对某个模板的安装位置，最近在前（详情页）。
    async fn installs_for_slug(
        &self,
        user_id: &str,
        slug: &str,
    ) -> Result<Vec<BotMarketInstall>, StoreError>;
}

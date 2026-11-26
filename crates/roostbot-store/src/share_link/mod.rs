//! 分享链接存储：**分享码 → 工作区 / 线程的匿名只读入口**。
//!
//! 与其它模块一样是存储中立 trait：实现见 [`MemoryShareLinkStore`] 与
//! [`PgShareLinkStore`]。权限（谁能建、谁能撤销）不在这里——存储层只回答
//! "有没有 / 是什么"，鉴权与 404 由 API 层决定。
//!
//! 三条不变量（与迁移 `0014_share_links.sql` 一一对应）：
//! 1. `code` 全局唯一，由 `roostbot-api::artifacts::share` 生成（8 位 base32，40 bit
//!    随机源，不可枚举）；
//! 2. `revoked_at` 非空 = 已撤销，公开访问**每次都读库判定**，所以撤销立即 404；
//! 3. `permissions` 只有 `read`：匿名可读、写操作永不开放。

pub mod memory;
pub mod pg;

pub use memory::MemoryShareLinkStore;
pub use pg::PgShareLinkStore;

use async_trait::async_trait;
use uuid::Uuid;

use crate::StoreError;

/// v1 唯一允许的权限。写权限没有写入路径，数据库的 check 也会拒绝。
pub const SHARE_PERMISSION_READ: &str = "read";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareLink {
    pub code: String,
    pub workspace_id: Uuid,
    /// 分享某个对话时非空；workspace 级分享为 `None`。
    pub thread_id: Option<Uuid>,
    /// 创建者（数据库 user_id）。
    pub created_by: String,
    pub title: Option<String>,
    pub shared_at: String,
    /// 非空 = 已撤销，公开访问一律 404。
    pub revoked_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ShareLink {
    /// 权限列表。v1 恒为 `["read"]`；写成方法是为了响应形状只有一个来源。
    #[must_use]
    pub fn permissions(&self) -> [&'static str; 1] {
        [SHARE_PERMISSION_READ]
    }

    /// 还能被匿名访问吗（未撤销）。
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// 建链接的输入。**`code` 由服务端生成**，客户端不能指定（否则可枚举）。
#[derive(Debug, Clone)]
pub struct NewShareLink {
    pub code: String,
    pub workspace_id: Uuid,
    pub thread_id: Option<Uuid>,
    pub created_by: String,
    pub title: Option<String>,
}

/// `PATCH` 的字段语义与制品一致：省略 = 不改；`title: null` = 清空。
#[derive(Debug, Clone, Default)]
pub struct ShareLinkPatch {
    pub title: Option<Option<String>>,
    /// `Some(true)` = 撤销（立即失效）；`Some(false)` = 恢复。
    pub revoked: Option<bool>,
}

#[async_trait]
pub trait ShareLinkStore: Send + Sync + std::fmt::Debug {
    /// 建链接。`code` 冲突返回 [`StoreError::Conflict`]（调用方换码重试）。
    async fn create(&self, link: NewShareLink) -> Result<ShareLink, StoreError>;

    /// 按分享码取。**不在这里过滤撤销状态**：公开访问需要区分 404 与"已撤销"，
    /// 由 API 层用 [`ShareLink::is_active`] 判定。
    async fn get(&self, code: &str) -> Result<Option<ShareLink>, StoreError>;

    /// 某线程的链接（迁移 0019 的 `share_links_one_per_thread` 保证最多一条）。
    ///
    /// 含已撤销：重新分享要复用同一个 code，所以不能按 `revoked_at` 过滤。
    async fn get_by_thread(&self, thread_id: Uuid) -> Result<Option<ShareLink>, StoreError>;

    /// 某工作区的链接（含已撤销，前端要展示"已撤销"状态）。
    async fn list(&self, workspace_id: Uuid, limit: usize) -> Result<Vec<ShareLink>, StoreError>;

    /// 改标题 / 撤销状态。不存在返回 `None`。
    async fn update(
        &self,
        code: &str,
        patch: ShareLinkPatch,
    ) -> Result<Option<ShareLink>, StoreError>;
}

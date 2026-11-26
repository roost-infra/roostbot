//! 工作区存储接口与内存 / Postgres 两套实现。

pub mod memory;
pub mod pg;

pub use memory::MemoryWorkspaceStore;
pub use pg::PgWorkspaceStore;

use roostbot_core::WorkspaceId;
use roostbot_protocol::Workspace;

use crate::StoreError;

/// 工作区存储接口。形状照 [`crate::ThreadStore`]：只读写事实，不管 HTTP 与文件系统。
///
/// 两条不变量由实现保证（对应迁移 `0004_workspaces.sql`）：
/// 1. 每个用户最多一间 `home`——`ensure_home` 幂等，Postgres 靠部分唯一索引，
///    内存实现靠内部锁；
/// 2. `root_path` 一旦写定就不在 update 里改（它是文件的边界，改它等于换工作区）。
#[async_trait::async_trait]
pub trait WorkspaceStore: Send + Sync + std::fmt::Debug {
    /// 建工作区，返回**落库后**的事实（含服务端时间戳）。同用户重复 `home` → `Conflict`。
    async fn create(&self, workspace: Workspace) -> Result<Workspace, StoreError>;
    async fn get(&self, workspace_id: WorkspaceId) -> Result<Option<Workspace>, StoreError>;
    /// 只返回该用户的（归属过滤在存储层做，不靠调用方拼）。
    async fn list(&self, user_id: &str, limit: usize) -> Result<Vec<Workspace>, StoreError>;
    /// 改 name/description/access，刷新 `updated_at`。不存在 → `NotFound`。
    async fn update(&self, workspace: Workspace) -> Result<Workspace, StoreError>;
    /// 删元数据（不删 `root_path`）。`false` = 不存在或不属于该用户。
    async fn delete(&self, workspace_id: WorkspaceId, user_id: &str) -> Result<bool, StoreError>;
    /// 幂等取/建该用户的 `home`：已存在时返回已有的（传入的 id 被丢弃）。
    async fn ensure_home(&self, workspace: Workspace) -> Result<Workspace, StoreError>;
    /// 整批写 `position`（0 基，按 `ids` 顺序）。不属于该用户的 id 被忽略。
    ///
    /// 列表排序是 `position nulls last, updated_at desc`：没参与重排的工作区
    /// 仍按"最近修改"排在后面。顺序由存储层决定，不靠调用方回读。
    async fn reorder(&self, user_id: &str, ids: &[WorkspaceId]) -> Result<(), StoreError>;
}

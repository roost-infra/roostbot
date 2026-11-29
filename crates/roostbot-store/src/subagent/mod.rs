//! 子代理登记表（迁移 `0026_subagents.sql`）。
//!
//! 数据模型上子代理**就是另一个线程**（ADR 0006：`threads.parent_thread_id` 一列就够）。
//! 这张表只补三件线程列表达不了的事：
//!
//! 1. **短名字**：工具与模型只认 `sa-xxxxxxxx`（`SubAgentHandle::id`），不暴露 UUID；
//! 2. **并发槽位**：每个父线程同时最多 N 个在跑的子代理。`(parent_thread_id, slot)`
//!    的部分唯一索引（`where status = 'running'`）把这条不变量写进数据库，
//!    不是只写在应用层（AGENTS.md 第 4 条）；
//! 3. **深度与终态**：`depth` 用来挡递归（最多 2 层），`status` 让
//!    `PUT /subagents/{name}` 能在子线程已经结束后幂等地回答 `finished`。
//!
//! 子线程本身仍然由 [`crate::ThreadStore`] 管理；`DELETE /subagents/{name}`
//! 只解除关联（`threads.parent_thread_id = null` + 删这一行），**不删线程**。

pub mod memory;
pub mod pg;

pub use memory::MemorySubAgentStore;
pub use pg::PgSubAgentStore;

use async_trait::async_trait;
use roostbot_core::{CheckpointWrite, RunId, SubAgentCheckpoint, ThreadId, TurnId};
use roostbot_protocol::TurnStatus;
use thiserror::Error;

use crate::StoreError;

/// 子代理名（`SubAgentHub::next_id` 生成的 `sa-<8 hex>`）的最大长度。
///
/// 只用于校验与数据库列宽；名字是**应用生成**的，不接受用户输入。
pub const MAX_NAME_LEN: usize = 64;

/// 子代理的终态/在跑态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubAgentStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl SubAgentStatus {
    /// 数据库里的取值。改动即迁移变更。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    /// 回合终态 → 子代理终态。`Interrupted`（审批插话）按失败归类：
    /// 它没有给出结论，父线程不该把它当成功摘要。
    #[must_use]
    pub const fn from_turn(status: TurnStatus) -> Self {
        match status {
            TurnStatus::Running => Self::Running,
            TurnStatus::Completed => Self::Completed,
            TurnStatus::Failed | TurnStatus::Interrupted => Self::Failed,
            TurnStatus::Cancelled => Self::Cancelled,
        }
    }
}

/// 登记一行。名字与线程 id 都唯一。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAgentRecord {
    pub name: String,
    pub thread_id: ThreadId,
    pub parent_thread_id: ThreadId,
    pub user_id: String,
    /// 发起 spawn 的父回合（完成通知写进这个 turn）。
    pub parent_turn_id: TurnId,
    /// 递归深度：根线程派生的子代理是 1，子代理再派生的是 2（上限见运行层）。
    pub depth: u32,
    /// 并发槽位（`1..=max_concurrency`）。终态后释放，`send` 重新占用。
    pub slot: u32,
    pub status: SubAgentStatus,
    pub role: Option<String>,
    /// 当前（或最后一个）回合的 run / turn，`wait` 据此订阅终态。
    pub run_id: RunId,
    pub turn_id: TurnId,
    /// 最后一次 `agent_message` 的文本（`result` / 完成通知用）。
    pub summary: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// `register` 的入参（借用，避免为一次插入 clone 一堆 String）。
#[derive(Debug, Clone, Copy)]
pub struct NewSubAgent<'a> {
    pub name: &'a str,
    pub thread_id: ThreadId,
    pub parent_thread_id: ThreadId,
    pub user_id: &'a str,
    pub parent_turn_id: TurnId,
    pub depth: u32,
    pub role: Option<&'a str>,
    pub run_id: RunId,
    pub turn_id: TurnId,
}

#[derive(Debug, Error)]
pub enum SubAgentStoreError {
    /// 该父线程的在跑子代理已达 `limit`（`slot` 全被占用）。
    #[error("子代理并发已达上限（limit={limit}）")]
    Full { limit: u32 },
    /// 名字或子线程已经登记过。
    #[error("子代理已登记: {0}")]
    Duplicate(String),
    #[error("未知的子代理: {0}")]
    NotFound(String),
    /// 子代理仍在跑：不能再起一个回合（线程级 409 的语义）。
    #[error("子代理仍在运行: {0}")]
    Running(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// 子代理登记表的存储接口。
#[async_trait]
pub trait SubAgentStore: Send + Sync + std::fmt::Debug {
    /// 登记一个**新**子代理：自动挑一个空闲并发槽位。
    ///
    /// 槽位不变量在数据库里（部分唯一索引）；实现遇到唯一冲突要换槽重试，
    /// 全部槽位被抢走才返回 [`SubAgentStoreError::Full`]。
    async fn register(
        &self,
        new: NewSubAgent<'_>,
        max_concurrency: u32,
    ) -> Result<SubAgentRecord, SubAgentStoreError>;

    async fn get(&self, name: &str) -> Result<Option<SubAgentRecord>, StoreError>;

    async fn by_thread(&self, thread_id: ThreadId) -> Result<Option<SubAgentRecord>, StoreError>;

    /// 某父线程派生的全部子代理（含已结束），按创建时间正序。
    ///
    /// `user_id` 是归属过滤：跨用户列出子代理等于泄露别人的对话。
    async fn list_by_parent(
        &self,
        parent_thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<SubAgentRecord>, StoreError>;

    /// `send`：为已结束的子代理重新占用一个槽并换到新回合。
    ///
    /// 仍在跑 → [`SubAgentStoreError::Running`]；没有空闲槽 →
    /// [`SubAgentStoreError::Full`]。
    async fn reopen(
        &self,
        name: &str,
        run_id: RunId,
        turn_id: TurnId,
        max_concurrency: u32,
    ) -> Result<SubAgentRecord, SubAgentStoreError>;

    /// 写终态与摘要。已经终态（或行已删除）时是幂等的 no-op。
    async fn finish(
        &self,
        name: &str,
        status: SubAgentStatus,
        summary: Option<&str>,
    ) -> Result<(), StoreError>;

    /// 移除登记（`DELETE /subagents/{name}`）。`false` = 本来就没有。
    async fn remove(&self, name: &str) -> Result<bool, StoreError>;

    /// 读断点（issue #190）。没写过 → `None`。
    ///
    /// 没写过的语义是"这个子代理还没有值得恢复的东西"，不是错误。
    async fn checkpoint(&self, name: &str) -> Result<Option<SubAgentCheckpoint>, StoreError>;

    /// 写断点的**一部分**（列级 patch，`None` = 不动这一列）。
    ///
    /// 三个写入者各管一列（见迁移 `0051_subagent_checkpoint.sql`）：报告、
    /// 水位、目标/约束。整行覆盖会让后写的抹掉先写的，所以这里只有 patch。
    /// 行不存在时先插入再 patch（`on conflict do update`），因此不需要单独的
    /// "建断点"调用。
    async fn save_checkpoint(
        &self,
        name: &str,
        write: CheckpointWrite<'_>,
    ) -> Result<SubAgentCheckpoint, StoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_db_strings() {
        for status in [
            SubAgentStatus::Running,
            SubAgentStatus::Completed,
            SubAgentStatus::Failed,
            SubAgentStatus::Cancelled,
        ] {
            assert_eq!(SubAgentStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(SubAgentStatus::parse("nope"), None);
    }

    #[test]
    fn turn_status_maps_to_agent_status() {
        assert_eq!(
            SubAgentStatus::from_turn(TurnStatus::Completed),
            SubAgentStatus::Completed
        );
        assert_eq!(
            SubAgentStatus::from_turn(TurnStatus::Cancelled),
            SubAgentStatus::Cancelled
        );
        assert_eq!(
            SubAgentStatus::from_turn(TurnStatus::Failed),
            SubAgentStatus::Failed
        );
        assert_eq!(
            SubAgentStatus::from_turn(TurnStatus::Interrupted),
            SubAgentStatus::Failed
        );
        assert!(SubAgentStatus::Cancelled.is_terminal());
        assert!(!SubAgentStatus::Running.is_terminal());
    }
}

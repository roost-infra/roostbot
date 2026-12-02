//! 线程元数据：反馈 / 已读 / 定时唤醒 / 市场观察（迁移 `0019_thread_lifecycle.sql`）。
//!
//! **一个 trait 四个功能**：它们都不是线程历史，但都以 `(thread_id, user_id)` 为键、
//! 都随线程级联删除。按功能开四个 trait 会让 `Stores` 一次多四行、每个批次都改
//! `state.rs`；合成一个 [`ThreadMetaStore`] 后 `Stores` 只多一个字段。
//!
//! 调度语义与 automations 一致：**到期唤醒的权威是 `thread_wakeups.fire_at`**，
//! worker 用 `for update skip locked` 认领（见 [`ThreadMetaStore::claim_due_wakeups`]），
//! 进程里不放定时器。

pub mod memory;
pub mod pg;

pub use memory::MemoryThreadMetaStore;
pub use pg::PgThreadMetaStore;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_core::ThreadId;
use thiserror::Error;
use uuid::Uuid;

/// 元数据存储错误。字段级校验（rating 取值、UUID 格式）在 API 层做，
/// 这里只表达"存储不可用"。
#[derive(Debug, Error)]
pub enum ThreadMetaStoreError {
    #[error("线程元数据存储不可用: {0}")]
    Unavailable(String),
}

impl ThreadMetaStoreError {
    #[must_use]
    pub fn unavailable(err: &sqlx::Error) -> Self {
        Self::Unavailable(err.to_string())
    }
}

/// 一条反馈（每用户每线程一条）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feedback {
    pub thread_id: ThreadId,
    pub user_id: String,
    /// `up` / `down`；取值合法性由 API 层先校验。
    pub rating: String,
    pub comment: Option<String>,
    pub item_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewFeedback {
    pub thread_id: ThreadId,
    pub user_id: String,
    pub rating: String,
    pub comment: Option<String>,
    pub item_id: Option<Uuid>,
}

/// 唤醒的生命周期。`fired` 是终态（worker 已认领并起过回合）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeupStatus {
    Pending,
    Fired,
    Cancelled,
}

impl WakeupStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Fired => "fired",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "fired" => Some(Self::Fired),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// 一条定时唤醒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wakeup {
    pub id: Uuid,
    pub thread_id: ThreadId,
    pub user_id: String,
    /// RFC 3339。
    pub fire_at: String,
    pub prompt: String,
    pub status: WakeupStatus,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewWakeup {
    pub id: Uuid,
    pub thread_id: ThreadId,
    pub user_id: String,
    /// RFC 3339；服务端校验格式后才落库。
    pub fire_at: String,
    pub prompt: String,
}

#[async_trait]
pub trait ThreadMetaStore: Send + Sync + std::fmt::Debug {
    /// 该用户对该线程的反馈；没有返回 `None`。
    async fn feedback(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Option<Feedback>, ThreadMetaStoreError>;

    /// 覆盖写：同一用户重复提交只有一行。
    async fn set_feedback(&self, feedback: NewFeedback) -> Result<Feedback, ThreadMetaStoreError>;

    /// 删除反馈；返回是否真的删掉了一行。
    async fn delete_feedback(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<bool, ThreadMetaStoreError>;

    /// 已读游标；没有行返回 `None`（API 按 0 展示）。
    async fn seen(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Option<u64>, ThreadMetaStoreError>;

    /// 写已读游标（只前进不后退）。
    async fn set_seen(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        last_seen_item_seq: u64,
    ) -> Result<(), ThreadMetaStoreError>;

    async fn arm_wakeup(&self, wakeup: NewWakeup) -> Result<Wakeup, ThreadMetaStoreError>;

    /// 该线程的唤醒列表（按 `fire_at` 升序）。
    async fn list_wakeups(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<Wakeup>, ThreadMetaStoreError>;

    /// 取消 pending 的唤醒。`ids` 为空且 `all` 为真 = 全部取消。
    async fn cancel_wakeups(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        ids: Option<&[Uuid]>,
        all: bool,
    ) -> Result<u64, ThreadMetaStoreError>;

    /// 认领到期唤醒（`pending` 且 `fire_at <= now`），认领即置 `fired`。
    async fn claim_due_wakeups(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Wakeup>, ThreadMetaStoreError>;

    /// 市场观察的自选列表；没有行返回空（v1 空列表合法）。
    async fn market_watch(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<String>, ThreadMetaStoreError>;

    /// 覆盖当前线程的 watch 列表（空 = 清空）。
    async fn set_market_watch(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        symbols: &[String],
    ) -> Result<(), ThreadMetaStoreError>;
}

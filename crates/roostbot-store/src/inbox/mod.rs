//! 线程收件箱（迁移 `0032_thread_inbox.sql`）：steering / queue / interrupt。
//!
//! 语义（对照 DSH 的 `ReactLoopInbox`，见 `docs/design/thread-inbox.md`）：
//!
//! | 概念 | 消费时机 | 存储里的 `kind` |
//! |---|---|---|
//! | 下一步输入（steering） | 引擎**每一步**组装请求前 | `steer` |
//! | 排队的新回合（queued prompt） | **回合边界**，一次一条 | `queue` |
//! | 打断（先取消再排队） | 回合边界（取消之后） | `interrupt` |
//!
//! 这一层只做**存储与原子 claim**，不做语义判断：
//! - [`InboxStore::claim_steering`] 按 `run_id` 一次取走全部 pending steer；
//! - [`InboxStore::claim_next_queued`] 按到达顺序一次取走一条（任何 kind）；
//! - [`InboxStore::cancel`] 只能撤销 pending（已取走的不回滚；
//!   消费失败的回滚是 [`InboxStore::requeue`]）。
//!
//! **原子性论证**：两套实现都保证"判断 status = pending"与"改成 claimed"
//! 是一个不可分割的动作。PG 用单条 `update … where status = 'pending' …
//! returning`（行锁）；内存用一把 `Mutex` 把整个 claim 包住。多 worker 抢
//! 同一条时只有一个能拿到 `Some`/非空结果。
//!
//! **items 才是历史真相**：steer 被取走之后由引擎落成 `ItemKind::UserMessage`
//! （`roostbot-wire` 的映射层负责），这张表只是暂存与状态。

pub mod memory;
pub mod pg;

pub use memory::MemoryInboxStore;
pub use pg::PgInboxStore;

use async_trait::async_trait;
use roostbot_core::{ItemId, RunId, ThreadId};

use crate::StoreError;

/// 收件箱行的种类。字符串即数据库 `kind` 列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboxKind {
    /// 插进当前回合的下一步（引擎每步 claim）。
    Steer,
    /// 当前回合结束后开新回合（回合边界一次一条）。
    Queue,
    /// 先取消当前回合，再按 queue 处理。
    Interrupt,
}

impl InboxKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Queue => "queue",
            Self::Interrupt => "interrupt",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "steer" => Some(Self::Steer),
            "queue" => Some(Self::Queue),
            "interrupt" => Some(Self::Interrupt),
            _ => None,
        }
    }
}

/// 状态机：`pending → claimed → delivered`，或 `pending → cancelled`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboxStatus {
    Pending,
    Claimed,
    Delivered,
    Cancelled,
}

impl InboxStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Delivered => "delivered",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "claimed" => Some(Self::Claimed),
            "delivered" => Some(Self::Delivered),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// 一条收件箱消息。`id` 同时是它最终落成 item 时的 `ItemId`（steer），
/// 这样 202 返回的 `inbox_id` 与历史里的 item id 对得上，前端可以按 id 去重。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    pub id: ItemId,
    pub thread_id: ThreadId,
    pub user_id: String,
    /// steer 绑定到它要进入的那个 run；queue / interrupt 为 `None`。
    pub run_id: Option<RunId>,
    pub kind: InboxKind,
    pub content: String,
    /// v1 只接受空数组（真上传走 artifact 链）。
    pub attachments: Vec<serde_json::Value>,
    pub status: InboxStatus,
    pub idempotency_key: Option<String>,
    /// UTC、毫秒、`Z`；字符串序 = 时间序。
    pub created_at: String,
    /// 被 claim 的时间（`pending` 时为 `None`）。
    pub claimed_at: Option<String>,
}

/// [`InboxStore::append`] 的入参（借用，避免为一次插入 clone 一堆 String）。
#[derive(Debug, Clone, Copy)]
pub struct NewInboxItem<'a> {
    pub id: ItemId,
    pub thread_id: ThreadId,
    pub user_id: &'a str,
    pub run_id: Option<RunId>,
    pub kind: InboxKind,
    pub content: &'a str,
    pub attachments: &'a [serde_json::Value],
    pub idempotency_key: Option<&'a str>,
}

/// 收件箱存储接口。
#[async_trait]
pub trait InboxStore: Send + Sync + std::fmt::Debug {
    /// 追加一条 pending 消息。
    ///
    /// **幂等**：带 `idempotency_key` 且同一线程已存在同 key 的行时，返回已有行，
    /// 不新增（`id` 也相同）。不带 key 的消息永不冲突。
    async fn append(&self, new: NewInboxItem<'_>) -> Result<InboxItem, StoreError>;

    /// 取走该 run 的全部 pending steer，按到达顺序返回。
    ///
    /// 原子：多个消费者同时 claim 同一批时，每条只会被一个拿到。
    async fn claim_steering(&self, run_id: RunId) -> Result<Vec<InboxItem>, StoreError>;

    /// 回合边界取走**一条** pending（任何 kind，按到达顺序）。
    ///
    /// 原子：并发 claim 只有一个返回 `Some`。
    async fn claim_next_queued(&self, thread_id: ThreadId)
    -> Result<Option<InboxItem>, StoreError>;

    /// 撤销一条 pending；返回是否真的撤销了（已被取走 / 已取消 → `false`）。
    async fn cancel(&self, thread_id: ThreadId, id: ItemId) -> Result<bool, StoreError>;

    /// 消费确认：`claimed → delivered`。返回是否改到了行。
    async fn deliver(&self, id: ItemId) -> Result<bool, StoreError>;

    /// 消费失败回滚：`claimed → pending`（下个回合边界再试）。
    async fn requeue(&self, id: ItemId) -> Result<bool, StoreError>;

    /// 线程当前 pending 列表（按到达顺序）。
    async fn list_pending(&self, thread_id: ThreadId) -> Result<Vec<InboxItem>, StoreError>;
}

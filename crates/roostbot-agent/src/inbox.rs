//! 收件箱消费接口：引擎在**每步组装请求前**与**回合边界**向它要消息。
//!
//! 为什么是 trait 而不是直接依赖 `roostbot-store`：引擎是同步/异步混合的循环，
//! 不持有数据库句柄；`roostbot-api` 用 `InboxStore` 实现它（见
//! `crates/roostbot-api/src/inbox.rs`），测试用内存实现。这样循环只认识
//! "一条待插入的输入"（[`InboxMessage`]），不知道 steer/queue 的存储细节。
//!
//! 两种消费时机（与 DSH 的 `ReactLoopInbox::claim` 对应）：
//!
//! - [`AgentInbox::claim_steering`]：每个 **step** 边界取走全部 pending steer，
//!   引擎把它们**追加**到 `ctx.messages` 末尾（只追加、不重排，前缀缓存友好），
//!   并落成 `ItemKind::UserMessage`（历史真相）。
//! - [`AgentInbox::claim_next_queued`]：每个 **turn** 边界取走一条 queued prompt，
//!   引擎把它交给起跑方（`spawn_run`），由后者在旧 run 落库后开新回合。
//!
//! 失败语义刻意是"取不到就不做事"：`roostbot-api` 的实现把存储错误降级成
//! 空结果并打 WARN。收件箱是**尽力而为的旁路**，不该让一个正在进行的好回合
//! 因为收件箱读失败而失败。

use async_trait::async_trait;
use roostbot_core::{ItemId, RunId, ThreadId};

/// 收件箱消息的种类。字符串即数据库 `kind` 列的取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Steer,
    Queue,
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
}

/// "这次取走意味着什么"，进 `AgentEvent::InboxSpliced` 与线上 `inbox_spliced` 帧。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxDisposition {
    /// steer 已被追加进下一步上下文。
    Steered,
    /// 回合中收到、已存着（HTTP 层回执用；引擎不会发这个值）。
    Queued,
    /// 回合边界被取走，将开新回合。
    Claimed,
    /// 打断消息（HTTP 层回执用；引擎不会发这个值）。
    Interrupted,
}

impl InboxDisposition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Steered => "steered",
            Self::Queued => "queued",
            Self::Claimed => "claimed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// 引擎从收件箱拿到的一条输入。
///
/// `id` 是收件箱行 id：steer 落成 `ItemKind::UserMessage` 时**原样用作 item id**，
/// 所以 `POST …/messages` 202 里的 `inbox_id` 与历史里的 item id 对得上。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxMessage {
    pub id: ItemId,
    pub text: String,
    pub kind: InboxKind,
}

/// 引擎侧的收件箱读取接口。实现负责把存储错误降级为空结果（见模块文档）。
#[async_trait]
pub trait AgentInbox: Send + Sync + std::fmt::Debug {
    /// 取走该 run 的全部 pending steering（按到达顺序）。
    async fn claim_steering(&self, run_id: RunId) -> Vec<InboxMessage>;

    /// 回合边界取走一条 queued prompt（按到达顺序）；没有则 `None`。
    async fn claim_next_queued(&self, thread_id: ThreadId) -> Option<InboxMessage>;
}

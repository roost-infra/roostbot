//! 线程存储与历史投影（骨架）。
//!
//! 参考 Codex 的 `thread-store`：**存储中立的 trait** + 一层 **projection**
//! 把"事实"（turn / item 行）装配成 UI 要的视图。
//!
//! 分工：
//! - `ThreadStore`：只负责读写事实，不关心 UI；
//! - `HistoryProjection`：把事实装配成"一个 turn 下面有哪些 item、按什么顺序"；
//! - `RetentionPolicy`：多久、多大之后可以归档（对应 Codex 的 rollout 冷压缩）。

use roostbot_core::ThreadId;
use roostbot_protocol::{Item, Thread, Turn, TurnStatus};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("线程不存在: {0}")]
    NotFound(ThreadId),
    #[error("存储不可用: {0}")]
    Unavailable(String),
    #[error("并发冲突: {0}")]
    Conflict(String),
}

/// 一次加载出来的全部事实。
#[derive(Debug, Clone, Default)]
pub struct StoredThread {
    pub thread: Option<Thread>,
    pub turns: Vec<Turn>,
    pub items: Vec<Item>,
}

/// 新产生的事实（写入用）。
#[derive(Debug, Clone)]
pub enum ThreadEvent {
    TurnStarted(Turn),
    ItemUpserted(Item),
    TurnFinished {
        thread_id: ThreadId,
        turn_id: roostbot_core::TurnId,
        status: TurnStatus,
    },
}

/// 存储接口。实现可以是 Postgres、本地文件，或对另一个服务的 RPC。
#[async_trait::async_trait]
pub trait ThreadStore: Send + Sync + std::fmt::Debug {
    async fn create(&self, thread: Thread) -> Result<(), StoreError>;
    async fn load(&self, thread_id: ThreadId) -> Result<StoredThread, StoreError>;
    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError>;
    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError>;
}

/// 一个 turn 的视图。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnView {
    pub turn: Turn,
    pub items: Vec<Item>,
}

/// 把事实装配成视图。
///
/// 骨架规则：按 `turn.index` 排序，turn 内按 item id 排序（UUIDv7 天然按生成时间有序）。
/// Codex 的 `thread_history_projection.rs` 做的是同一件事，但还要处理
/// 压缩、工具输出折叠、图片映射——那些等有真实数据再补。
#[derive(Debug, Default, Clone, Copy)]
pub struct HistoryProjection;

impl HistoryProjection {
    #[must_use]
    pub fn project(stored: &StoredThread) -> Vec<TurnView> {
        let mut turns = stored.turns.clone();
        turns.sort_by_key(|turn| turn.index);
        turns
            .into_iter()
            .map(|turn| {
                let mut items: Vec<Item> = stored
                    .items
                    .iter()
                    .filter(|item| item.turn_id == turn.id)
                    .cloned()
                    .collect();
                items.sort_by_key(|item| item.id.as_uuid());
                TurnView { turn, items }
            })
            .collect()
    }
}

/// 保留策略。骨架：只描述意图，不做清理。
#[derive(Debug, Clone, Copy)]
pub struct RetentionPolicy {
    /// 超过这个天数的 turn 可以归档。
    pub max_age_days: u32,
    /// 单线程超过这个体量可以压缩。
    pub max_items_per_thread: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_age_days: 90,
            max_items_per_thread: 5_000,
        }
    }
}

impl RetentionPolicy {
    #[must_use]
    pub const fn should_archive(&self, age_days: u32, item_count: usize) -> bool {
        age_days > self.max_age_days || item_count > self.max_items_per_thread
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::{RunId, TurnId};
    use roostbot_protocol::item::{ItemId, ItemKind, ItemStatus, TurnStatus};

    fn turn(thread: ThreadId, index: u32) -> Turn {
        Turn {
            id: TurnId::now(),
            thread_id: thread,
            run_id: RunId::now(),
            index,
            status: TurnStatus::Completed,
        }
    }

    fn item(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::AgentMessage {
                text: text.to_owned(),
            },
        }
    }

    #[test]
    fn projection_groups_items_by_turn_and_sorts() {
        let thread = ThreadId::now();
        let second = turn(thread, 2);
        let first = turn(thread, 1);
        let a = item(first.id, "a");
        let b = item(second.id, "b");

        let stored = StoredThread {
            thread: None,
            // 故意乱序传入
            turns: vec![second.clone(), first.clone()],
            items: vec![b.clone(), a.clone()],
        };
        let views = HistoryProjection::project(&stored);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].turn.index, 1);
        assert_eq!(views[0].items.len(), 1);
        assert_eq!(views[1].turn.index, 2);
    }

    #[test]
    fn empty_turn_projects_to_no_items() {
        let thread = ThreadId::now();
        let stored = StoredThread {
            thread: None,
            turns: vec![turn(thread, 1)],
            items: vec![],
        };
        let views = HistoryProjection::project(&stored);
        assert_eq!(views.len(), 1);
        assert!(views[0].items.is_empty());
    }

    #[test]
    fn retention_archives_on_age_or_volume() {
        let policy = RetentionPolicy::default();
        assert!(!policy.should_archive(10, 100));
        assert!(policy.should_archive(91, 100));
        assert!(policy.should_archive(10, 5_001));
    }
}

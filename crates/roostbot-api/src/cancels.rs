//! 在飞回合的**取消登记表**（批次 3.5）。
//!
//! 引擎是协作式取消（`roostbot_agent::cancel`）：外部只能改一个
//! [`CancelFlag`]，引擎在检查点自己退出并发 `RunFinished(Cancelled)`。
//! 这个表就是「HTTP 的 interrupt」与「后台引擎」之间的唯一握手点：
//!
//! - [`AppState`](crate::AppState) 在 `start_turn` 里 `register`，把返回的
//!   `Arc<CancelFlag>` 传给 `Engine::with_cancellation`；
//! - `POST …/interrupt` 按 `(thread_id, turn_id)` 找到同一面 flag 并 `cancel()`；
//! - 回合结束后 `spawn_run` 调用 [`Cancels::remove`]，表不随回合数增长。
//!
//! 表本身**不是持久化**：进程重启后已结束的回合由 `ThreadStore::run_for_turn`
//! 从 `runs.status` 回答「已结束」；只有真正在飞的回合才需要这面 flag。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use roostbot_agent::cancel::CancelFlag;
use roostbot_core::{RunId, ThreadId, TurnId};

/// 超过这个时间仍未移除的登记视为泄漏（与 `RunHub` 的兜底一致）。
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

#[derive(Debug)]
struct Entry {
    thread_id: ThreadId,
    turn_id: TurnId,
    flag: Arc<CancelFlag>,
    registered_at: Instant,
}

/// 可克隆的取消登记表（内部全是 `Arc`）。
#[derive(Debug, Clone, Default)]
pub struct Cancels {
    inner: Arc<Mutex<HashMap<RunId, Entry>>>,
}

impl Cancels {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 为一个新回合登记取消标记，返回要交给引擎的那面 flag。
    pub fn register(&self, thread_id: ThreadId, run_id: RunId, turn_id: TurnId) -> Arc<CancelFlag> {
        self.sweep();
        let flag = Arc::new(CancelFlag::new());
        self.inner.lock().expect("取消表锁未被毒化").insert(
            run_id,
            Entry {
                thread_id,
                turn_id,
                flag: flag.clone(),
                registered_at: Instant::now(),
            },
        );
        flag
    }

    /// 按 `(thread_id, turn_id)` 找到在飞的 run 并设置取消标记。
    ///
    /// 返回 `Some(run_id)` 表示确实打到一面在飞的 flag 上；`None` 表示这面
    /// flag 不在本进程（已结束、或由别的副本执行）——调用方据此查存储。
    pub fn cancel_for_turn(&self, thread_id: ThreadId, turn_id: TurnId) -> Option<RunId> {
        let inner = self.inner.lock().expect("取消表锁未被毒化");
        let (run_id, entry) = inner
            .iter()
            .find(|(_, entry)| entry.thread_id == thread_id && entry.turn_id == turn_id)?;
        // 先取到 flag 再放锁：cancel 只碰 `CancelFlag`，不需要持有表锁。
        entry.flag.cancel();
        Some(*run_id)
    }

    /// 按 run id 取消（收件箱的 `mode=interrupt` 用：HTTP 层手里只有
    /// `running_run` 给的 run，没有 turn id，不该为此再查一次存储）。
    ///
    /// 返回 `false` = 这面 flag 不在本进程（run 已结束或由别的副本执行）。
    pub fn cancel_run(&self, run_id: RunId) -> bool {
        let inner = self.inner.lock().expect("取消表锁未被毒化");
        let Some(entry) = inner.get(&run_id) else {
            return false;
        };
        entry.flag.cancel();
        true
    }

    /// 回合结束：移除登记。重复移除无副作用。
    pub fn remove(&self, run_id: RunId) {
        self.inner.lock().expect("取消表锁未被毒化").remove(&run_id);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().expect("取消表锁未被毒化").len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 清掉长期未结束的登记（回合卡死时的兜底）。
    fn sweep(&self) {
        let mut inner = self.inner.lock().expect("取消表锁未被毒化");
        inner.retain(|_, entry| entry.registered_at.elapsed() < STALE_AFTER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_agent::cancel::Cancellation;

    #[test]
    fn register_cancel_and_remove_are_scoped_to_turn() {
        let cancels = Cancels::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        let turn = TurnId::now();
        let flag = cancels.register(thread, run, turn);

        // 别的线程 / 别的 turn 找不到。
        assert!(cancels.cancel_for_turn(ThreadId::now(), turn).is_none());
        assert!(cancels.cancel_for_turn(thread, TurnId::now()).is_none());

        assert_eq!(cancels.cancel_for_turn(thread, turn), Some(run));
        assert!(flag.is_cancelled(), "同一面 flag 必须被设置");

        cancels.remove(run);
        assert!(cancels.is_empty());
        assert!(cancels.cancel_for_turn(thread, turn).is_none());
    }
}

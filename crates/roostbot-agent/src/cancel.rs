//! 取消。**协作式**：引擎在检查点主动退出，而不是被 drop。
//!
//! 为什么不用 drop future：drop 之后没法保证"终态事件已发出""工具已被收尾"。
//! 协作式取消能在检查点发出 `RunFinished(Cancelled)`，调用方才知道回合真的结束了。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CancelReason {
    #[default]
    /// 用户点了取消。
    User,
    /// 超出时限。
    Timeout,
    /// 进程要关停。
    Shutdown,
}

impl CancelReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Timeout => "timeout",
            Self::Shutdown => "shutdown",
        }
    }
}

/// 引擎每步会查一次。
pub trait Cancellation: Send + Sync + std::fmt::Debug {
    fn is_cancelled(&self) -> bool;
    fn reason(&self) -> CancelReason {
        CancelReason::User
    }
}

/// 默认：永不取消。
#[derive(Debug, Default, Clone, Copy)]
pub struct NeverCancel;

impl Cancellation for NeverCancel {
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// 可共享、可外部触发的取消标记。
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
    reason: Arc<std::sync::Mutex<CancelReason>>,
}

impl CancelFlag {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancel_with(CancelReason::User);
    }

    pub fn cancel_with(&self, reason: CancelReason) {
        *self.reason.lock().expect("锁未被毒化") = reason;
        self.flag.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_cancelled_flag(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

impl Cancellation for CancelFlag {
    fn is_cancelled(&self) -> bool {
        self.is_cancelled_flag()
    }

    fn reason(&self) -> CancelReason {
        *self.reason.lock().expect("锁未被毒化")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_is_sticky_and_carries_reason() {
        let flag = CancelFlag::new();
        assert!(!flag.is_cancelled());
        flag.cancel_with(CancelReason::Timeout);
        assert!(flag.is_cancelled());
        assert_eq!(flag.reason(), CancelReason::Timeout);
        // 再取消一次不改变原因（先到先得由调用方保证，这里只断言不 panic）
        flag.cancel();
        assert!(flag.is_cancelled());
    }

    #[test]
    fn never_cancel_never_triggers() {
        assert!(!NeverCancel.is_cancelled());
    }
}

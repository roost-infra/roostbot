//! 准入控制（背压）：**显式拒绝，不排队**。
//!
//! 一个 `Semaphore` 同时约束两类"在飞"资源：
//!
//! - **回合槽**：`POST …/messages` 接受回合时占一个，按 `run_id` 记账；
//!   回合真正结束时由 worker 调 [`Admission::release_turn`] 归还
//!   （骨架阶段 run 不会执行，所以会一直占着，见 `docs/design/skeletons.md` 第 12 行）。
//! - **SSE 连接**：连接建立时占一个，permit 随流存活；客户端断开 / 回合结束即释放。
//!
//! 拿不到 permit 时 handler 立刻返回 429 + `Retry-After`，**绝不** `acquire().await`
//! 把连接挂住 —— 排队只是把过载藏起来，最后以代理超时或内存耗尽的形式爆掉。
//! 上限来自 `ROOSTBOT_MAX_INFLIGHT_TURNS`，默认 [`DEFAULT_LIMIT`]。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use roostbot_core::RunId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 环境变量：在飞回合 + SSE 连接的总预算。
pub const ENV_KEY: &str = "ROOSTBOT_MAX_INFLIGHT_TURNS";
/// 默认上限（与 `docs/contracts/api-v1.md` 的背压约定一致）。
pub const DEFAULT_LIMIT: usize = 8;
/// 429 时回给客户端的等待秒数。
pub const RETRY_AFTER_SECS: u64 = 5;

/// 预算耗尽。handler 通过 `From` 映射成 `ApiError::TooManyRequests`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtCapacity {
    pub limit: usize,
}

impl fmt::Display for AtCapacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "在飞回合已达上限 {}", self.limit)
    }
}

impl std::error::Error for AtCapacity {}

/// 共享的准入预算。`Clone` 是廉价的（内部全是 `Arc`），随 `AppState` 克隆。
#[derive(Clone)]
pub struct Admission {
    limit: usize,
    semaphore: Arc<Semaphore>,
    /// 已接受但未结束的回合：permit 挂在 `run_id` 上，等 worker 释放。
    turns: Arc<Mutex<HashMap<RunId, OwnedSemaphorePermit>>>,
}

impl Admission {
    /// 从环境变量读取上限；非法值退回默认值（配置错误不该让进程起不来）。
    #[must_use]
    pub fn from_env() -> Self {
        let limit = std::env::var(ENV_KEY)
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|limit| *limit > 0)
            .unwrap_or(DEFAULT_LIMIT);
        Self::with_limit(limit)
    }

    /// 显式指定上限（测试与将来的配置接线用）。`0` 会被抬到 `1`。
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        let limit = limit.max(1);
        Self {
            limit,
            semaphore: Arc::new(Semaphore::new(limit)),
            turns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// 当前被占用的回合槽数（不含 SSE 连接）。
    #[must_use]
    pub fn in_flight_turns(&self) -> usize {
        self.turns.lock().expect("准入表锁未被毒化").len()
    }

    /// 占用一个回合槽。返回 `Err` 表示已满，调用方应回 429。
    pub fn try_acquire_turn(&self, run_id: RunId) -> Result<(), AtCapacity> {
        let permit = self
            .semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| AtCapacity { limit: self.limit })?;
        // 同一 run 重复占用只保留一个 permit（旧的在这里 drop，等价于先释放）。
        self.turns
            .lock()
            .expect("准入表锁未被毒化")
            .insert(run_id, permit);
        Ok(())
    }

    /// 回合结束，归还槽位（worker 接入后调用）。
    pub fn release_turn(&self, run_id: RunId) {
        self.turns.lock().expect("准入表锁未被毒化").remove(&run_id);
    }

    /// 占用一个 SSE 连接槽。permit 由调用方随流持有，drop 即释放。
    pub fn try_acquire_stream(&self) -> Result<OwnedSemaphorePermit, AtCapacity> {
        self.semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| AtCapacity { limit: self.limit })
    }
}

impl fmt::Debug for Admission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Admission")
            .field("limit", &self.limit)
            .field("in_flight_turns", &self.in_flight_turns())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_slots_are_leased_and_released_explicitly() {
        let admission = Admission::with_limit(1);
        let first = RunId::now();
        let second = RunId::now();

        admission.try_acquire_turn(first).unwrap();
        assert_eq!(admission.in_flight_turns(), 1);
        assert_eq!(
            admission.try_acquire_turn(second).unwrap_err(),
            AtCapacity { limit: 1 }
        );

        admission.release_turn(first);
        assert_eq!(admission.in_flight_turns(), 0);
        assert!(admission.try_acquire_turn(second).is_ok());
    }

    #[test]
    fn streams_share_the_budget_and_release_on_drop() {
        let admission = Admission::with_limit(1);
        let permit = admission.try_acquire_stream().unwrap();
        assert!(admission.try_acquire_turn(RunId::now()).is_err());

        drop(permit);
        assert!(admission.try_acquire_turn(RunId::now()).is_ok());
    }

    #[test]
    fn zero_limit_is_raised_to_one() {
        assert_eq!(Admission::with_limit(0).limit(), 1);
    }
}

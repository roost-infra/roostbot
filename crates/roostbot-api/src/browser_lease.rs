//! 浏览器接管仲裁：**一台工作区同一时刻只有一个"谁在动页面"**。
//!
//! 设计契约见 `docs/design/browser.md` §3。本模块只实现**浏览器这一侧**的租约：
//! 桌面接管（`routes/computers.rs`）有它自己的会话表与仲裁，两者**共享语义、
//! 不共享代码**（合并时不需要再对一次口径）。
//!
//! # 规则
//!
//! 1. **同一时刻只有一个持有者**：`take` 抢占旧持有者（旧的一侧在下一次 `renew`
//!    时拿到 `false`，前端据此落到"没持有"），`renew` 只续自己，`release` 只放自己。
//! 2. **人优先**：`Human` 的 `take` 总能拿到；`Agent` 的 `take` / 动手命令在
//!    `Human` 持有时被拒（[`TakeOutcome::Refused`] 的 `held_by_human`）。
//! 3. **过期即无主**：租约 TTL [`CONTROL_LEASE_TTL`]（60 秒），前端每 20 秒续租；
//!    过期后读取方看到 `None`，`renew` 拿到 `false`，页面状态不回滚。
//! 4. **内存有界**：状态表是进程内 `Mutex<HashMap<…>>`，10 分钟没有任何触碰的
//!    条目在惰性清扫时删掉（[`CONTROL_IDLE_TTL`]）。
//!
//! # 为什么是进程内
//!
//! 租约的每一次读写都跟着一个**正在进行的** HTTP 长请求 / WS 连接；没有跨副本
//! 的"谁在控制"语义要持久化（同一时刻的浏览器只在一个沙箱里）。多副本部署下
//! 两个副本可能各持一份——这与桌面批次的口径一致，记为已知限制，不在这里发明
//! 分布式锁。
//!
//! # 时间注入
//!
//! 所有判定都有 `*_at(now)` 变体（`pub(crate)`）：超时测试**不 sleep**，直接把
//! `Instant` 往后拨。公开方法只是 `Instant::now()` 的薄包装。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use roostbot_core::WorkspaceId;

/// 租约 TTL：前端 20 秒续一次，60 秒给两次失败重试的余量（设计文档 §3）。
pub const CONTROL_LEASE_TTL: Duration = Duration::from_secs(60);

/// 状态表条目没有**任何**触碰多久后清掉（防御性内存上限）。
pub const CONTROL_IDLE_TTL: Duration = Duration::from_secs(600);

/// 谁持有页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlKind {
    /// 人（前端连接）。
    Human,
    /// agent（run）。
    Agent,
}

impl ControlKind {
    /// 稳定的字符串形式（日志 / 测试断言）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
        }
    }
}

/// 一份生效中的租约。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlState {
    /// 持有者：前端连接 id 或 run id。
    pub holder: String,
    /// 人还是 agent。
    pub kind: ControlKind,
    /// 到点即无主。
    pub expires_at: Instant,
    /// 最后一次被触碰（`take` / `renew` / `release`），用于空闲清理。
    pub touched_at: Instant,
}

impl ControlState {
    /// 在 `now` 这一刻是否还有效。
    #[must_use]
    pub fn is_live(&self, now: Instant) -> bool {
        now < self.expires_at
    }
}

/// `take` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeOutcome {
    /// 现在归你（之前没人持有，或持有者就是你）。
    Granted,
    /// 你抢了别人；`previous` 是上一个持有者（它下一次 `renew` 会拿到 `false`）。
    TakenOver {
        /// 被抢占的持有者 id。
        previous: String,
    },
    /// 拒绝。`reason` 是稳定理由（当前只有 `held_by_human`）。
    Refused(&'static str),
}

impl TakeOutcome {
    /// 这次 `take` 之后是否持有页面。
    #[must_use]
    pub const fn held(&self) -> bool {
        !matches!(self, Self::Refused(_))
    }

    /// 被抢占的持有者。
    #[must_use]
    pub fn previous(&self) -> Option<&str> {
        match self {
            Self::TakenOver { previous } => Some(previous),
            Self::Granted | Self::Refused(_) => None,
        }
    }
}

/// 一个工作区的"谁在控制"。
#[derive(Debug, Default)]
pub struct ControlLease {
    states: Mutex<HashMap<WorkspaceId, ControlState>>,
}

impl ControlLease {
    /// 空的租约表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 请求 / 抢占控制权。
    ///
    /// `Human` 抢占任何持有者；`Agent` 在 `Human` 持有时被拒（`held_by_human`）。
    /// 同一持有者重复 `take` 是幂等续租（`Granted`）。
    pub fn take(&self, workspace_id: WorkspaceId, holder: &str, kind: ControlKind) -> TakeOutcome {
        self.take_at(workspace_id, holder, kind, Instant::now())
    }

    /// 续租，只续自己。不是持有者（含已过期）→ `false`。
    pub fn renew(&self, workspace_id: WorkspaceId, holder: &str) -> bool {
        self.renew_at(workspace_id, holder, Instant::now())
    }

    /// 释放，只放自己。不是持有者 → `false`（别人的租约不动）。
    pub fn release(&self, workspace_id: WorkspaceId, holder: &str) -> bool {
        self.release_at(workspace_id, holder, Instant::now())
    }

    /// 当前持有者；没有 / 已过期 → `None`。
    #[must_use]
    pub fn holder(&self, workspace_id: WorkspaceId) -> Option<ControlState> {
        self.holder_at(workspace_id, Instant::now())
    }

    /// 当前是否由**人**持有（agent 的动手命令据此被拒）。
    #[must_use]
    pub fn held_by_human(&self, workspace_id: WorkspaceId) -> bool {
        self.held_by_human_at(workspace_id, Instant::now())
    }

    /// `holder` 是不是当前持有者。
    #[must_use]
    pub fn is_holder(&self, workspace_id: WorkspaceId, holder: &str) -> bool {
        self.is_holder_at(workspace_id, holder, Instant::now())
    }

    /// 惰性清扫：删掉过期与长时间没碰的条目，返回删了几条。
    ///
    /// 每次读写都会先调用它（没有后台线程：租约只在有请求时才有意义）。
    pub fn sweep(&self) -> usize {
        self.sweep_at(Instant::now())
    }

    // ------------------------------------------------------------ 时间注入版

    pub(crate) fn take_at(
        &self,
        workspace_id: WorkspaceId,
        holder: &str,
        kind: ControlKind,
        now: Instant,
    ) -> TakeOutcome {
        let mut states = self.lock();
        gc(&mut states, now);
        let outcome = match states.get(&workspace_id) {
            Some(existing) if existing.holder == holder => TakeOutcome::Granted,
            Some(existing) if existing.kind == ControlKind::Human && kind == ControlKind::Agent => {
                TakeOutcome::Refused("held_by_human")
            }
            Some(existing) => TakeOutcome::TakenOver {
                previous: existing.holder.clone(),
            },
            None => TakeOutcome::Granted,
        };
        if outcome.held() {
            states.insert(
                workspace_id,
                ControlState {
                    holder: holder.to_owned(),
                    kind,
                    expires_at: now + CONTROL_LEASE_TTL,
                    touched_at: now,
                },
            );
        }
        outcome
    }

    pub(crate) fn renew_at(&self, workspace_id: WorkspaceId, holder: &str, now: Instant) -> bool {
        let mut states = self.lock();
        gc(&mut states, now);
        let Some(state) = states.get_mut(&workspace_id) else {
            return false;
        };
        if state.holder != holder {
            return false;
        }
        state.expires_at = now + CONTROL_LEASE_TTL;
        state.touched_at = now;
        true
    }

    pub(crate) fn release_at(&self, workspace_id: WorkspaceId, holder: &str, now: Instant) -> bool {
        let mut states = self.lock();
        gc(&mut states, now);
        if states
            .get(&workspace_id)
            .is_some_and(|state| state.holder == holder)
        {
            states.remove(&workspace_id);
            return true;
        }
        false
    }

    pub(crate) fn holder_at(
        &self,
        workspace_id: WorkspaceId,
        now: Instant,
    ) -> Option<ControlState> {
        let mut states = self.lock();
        gc(&mut states, now);
        states.get(&workspace_id).cloned()
    }

    pub(crate) fn held_by_human_at(&self, workspace_id: WorkspaceId, now: Instant) -> bool {
        self.holder_at(workspace_id, now)
            .is_some_and(|state| state.kind == ControlKind::Human)
    }

    pub(crate) fn is_holder_at(
        &self,
        workspace_id: WorkspaceId,
        holder: &str,
        now: Instant,
    ) -> bool {
        self.holder_at(workspace_id, now)
            .is_some_and(|state| state.holder == holder)
    }

    pub(crate) fn sweep_at(&self, now: Instant) -> usize {
        let mut states = self.lock();
        let before = states.len();
        gc(&mut states, now);
        before - states.len()
    }

    /// 测试用：直接塞一条状态（绕开 TTL 推算，验证空闲清理边界）。
    #[cfg(test)]
    pub(crate) fn insert_raw(&self, workspace_id: WorkspaceId, state: ControlState) {
        self.lock().insert(workspace_id, state);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<WorkspaceId, ControlState>> {
        self.states.lock().expect("控制租约锁未被毒化")
    }
}

/// 过期与空闲清理。**调用方已持有锁**。
fn gc(states: &mut HashMap<WorkspaceId, ControlState>, now: Instant) {
    states.retain(|_, state| {
        state.is_live(now) && now.saturating_duration_since(state.touched_at) < CONTROL_IDLE_TTL
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> WorkspaceId {
        WorkspaceId::now()
    }

    /// take → 持有；renew 只续自己；release 只放自己。
    #[test]
    fn a_lease_is_taken_renewed_and_released_by_its_holder_only() {
        let lease = ControlLease::new();
        let ws = workspace();
        let now = Instant::now();

        assert_eq!(
            lease.take_at(ws, "human-1", ControlKind::Human, now),
            TakeOutcome::Granted
        );
        let state = lease.holder_at(ws, now).expect("应持有");
        assert_eq!(state.holder, "human-1");
        assert_eq!(state.kind, ControlKind::Human);
        assert_eq!(state.expires_at, now + CONTROL_LEASE_TTL);

        // 别人续不了、也放不了。
        assert!(!lease.renew_at(ws, "human-2", now));
        assert!(!lease.release_at(ws, "human-2", now));
        assert!(lease.is_holder_at(ws, "human-1", now));

        // 自己续租把过期时间往后推。
        assert!(lease.renew_at(ws, "human-1", now + Duration::from_secs(30)));
        assert_eq!(
            lease
                .holder_at(ws, now + Duration::from_secs(30))
                .expect("仍持有")
                .expires_at,
            now + Duration::from_secs(30) + CONTROL_LEASE_TTL
        );

        assert!(lease.release_at(ws, "human-1", now + Duration::from_secs(31)));
        assert!(lease.holder_at(ws, now + Duration::from_secs(31)).is_none());
        // 重复释放幂等（返回 false，不报错）。
        assert!(!lease.release_at(ws, "human-1", now + Duration::from_secs(32)));
    }

    /// 冲突：人持有时 agent 的 take 被拒（`held_by_human`）；人的 take 抢占 agent。
    #[test]
    fn humans_win_the_conflict_and_agents_are_refused() {
        let lease = ControlLease::new();
        let ws = workspace();
        let now = Instant::now();

        // agent 先拿。
        assert_eq!(
            lease.take_at(ws, "run-1", ControlKind::Agent, now),
            TakeOutcome::Granted
        );
        // 人抢：拿到，旧持有者被记下来。
        assert_eq!(
            lease.take_at(ws, "human-1", ControlKind::Human, now),
            TakeOutcome::TakenOver {
                previous: "run-1".to_owned()
            }
        );
        assert!(lease.held_by_human_at(ws, now));
        // agent 再抢：拒绝，且**什么都没改**。
        assert_eq!(
            lease.take_at(ws, "run-2", ControlKind::Agent, now),
            TakeOutcome::Refused("held_by_human")
        );
        assert_eq!(
            lease.holder_at(ws, now).expect("人仍持有").holder,
            "human-1"
        );
        // 同一个 agent 重复 take 自己也是拒（它已经不是持有者）。
        assert!(!lease.take_at(ws, "run-1", ControlKind::Agent, now).held());
        // 人之间互相抢：后者拿到（前端旧连接下次 renew 得到 false）。
        assert_eq!(
            lease.take_at(ws, "human-2", ControlKind::Human, now),
            TakeOutcome::TakenOver {
                previous: "human-1".to_owned()
            }
        );
        assert!(lease.is_holder_at(ws, "human-2", now));
        assert!(!lease.renew_at(ws, "human-1", now), "被抢的旧持有者续不上");
    }

    /// 超时：60 秒后无主，renew 拿到 false，页面状态由调用方各自处理。
    #[test]
    fn a_lease_expires_after_its_ttl() {
        let lease = ControlLease::new();
        let ws = workspace();
        let now = Instant::now();
        lease.take_at(ws, "human-1", ControlKind::Human, now);

        // TTL 内还活着。
        assert!(
            lease
                .holder_at(
                    ws,
                    now + CONTROL_LEASE_TTL.saturating_sub(Duration::from_millis(1)),
                )
                .is_some()
        );
        // 到点即无主。
        assert!(lease.holder_at(ws, now + CONTROL_LEASE_TTL).is_none());
        assert!(!lease.held_by_human_at(ws, now + CONTROL_LEASE_TTL));
        assert!(!lease.renew_at(ws, "human-1", now + CONTROL_LEASE_TTL));
        assert!(!lease.is_holder_at(ws, "human-1", now + CONTROL_LEASE_TTL));
        // 过期之后 agent 可以正常拿。
        assert_eq!(
            lease.take_at(ws, "run-1", ControlKind::Agent, now + CONTROL_LEASE_TTL),
            TakeOutcome::Granted
        );
    }

    /// 空闲清理：10 分钟没碰的条目被惰性删掉（即使租约被强行续到很久以后）。
    #[test]
    fn an_idle_entry_is_swept_after_ten_minutes() {
        let lease = ControlLease::new();
        let ws = workspace();
        let now = Instant::now();
        lease.insert_raw(
            ws,
            ControlState {
                holder: "human-1".to_owned(),
                kind: ControlKind::Human,
                expires_at: now + Duration::from_secs(3600),
                touched_at: now,
            },
        );
        // 9 分钟：还在。
        assert_eq!(lease.sweep_at(now + Duration::from_secs(540)), 0);
        assert!(
            lease
                .holder_at(ws, now + Duration::from_secs(540))
                .is_some()
        );
        // 10 分钟：删。
        assert_eq!(lease.sweep_at(now + CONTROL_IDLE_TTL), 1);
        assert!(lease.holder_at(ws, now + CONTROL_IDLE_TTL).is_none());
        // 公开的 sweep 只是 Instant::now() 的包装，不 panic。
        assert_eq!(lease.sweep(), 0);
    }

    /// 过期条目在**任何**访问路径上都被清掉，表不会只增不减。
    #[test]
    fn expired_entries_do_not_pile_up() {
        let lease = ControlLease::new();
        let now = Instant::now();
        for index in 0..8 {
            lease.take_at(
                workspace(),
                &format!("human-{index}"),
                ControlKind::Human,
                now,
            );
        }
        assert_eq!(lease.sweep_at(now + CONTROL_LEASE_TTL), 8);
    }

    /// 空表 / 未知工作区：所有读都安全地回"没有"。
    #[test]
    fn an_unknown_workspace_has_no_holder() {
        let lease = ControlLease::new();
        let ws = workspace();
        assert!(lease.holder(ws).is_none());
        assert!(!lease.held_by_human(ws));
        assert!(!lease.is_holder(ws, "anyone"));
        assert!(!lease.renew(ws, "anyone"));
        assert!(!lease.release(ws, "anyone"));
    }
}

//! 回合租约与崩溃恢复（issue #55）。
//!
//! ## 问题
//!
//! 进程在回合中途死掉（OOM / 部署 / panic / 机器重启）时，`runs` 行永远停在
//! `running`。部分唯一索引 `runs_one_running_per_thread` 于是让这条线程再也
//! 起不了新回合：T9 之前是永久 `409 turn_in_progress`，T9 之后消息会被 steer 进
//! 一个**没有消费者**的收件箱——形状不同，出口一样。
//!
//! ## 机制（与 pi 的"开库翻状态"刻意不同）
//!
//! 我们多进程共享 PG，同一行可能属于**另一个还活着的进程**，不能一启动就翻。
//! 所以用**租约**决定谁有资格收口：
//!
//! 1. **心跳**：回合运行期间 [`RunHeartbeat`] 每 [`RunLease::heartbeat`] 秒写一次
//!    `runs.heartbeat_at`。心跳跑在独立 task 里，与引擎并发，所以
//!    `code_exec`（上限 300s）、审批等待（300s）这类长时间工具**不会**被误杀；
//! 2. **清扫**（[`reap_stale`]）：把 `coalesce(heartbeat_at, started_at) < now - lease`
//!    的 running 行收口成 `failed`（`error='interrupted'`），并在同一事务里写一条
//!    `error` item 让线程历史能解释"为什么断了"；
//! 3. **fencing**：心跳的 SQL 带 `where status = 'running'`。返回 `false` 说明这行
//!    已经被收口，[`RunHeartbeat`] 会**取消在飞的引擎**——否则会出现"行已 failed、
//!    引擎还在写同一个回合"的两个写手。
//!
//! ## 配置
//!
//! | 环境变量 | 默认 | 语义 |
//! |---|---|---|
//! | `ROOSTBOT_RUN_LEASE_SECS` | 900（15 分钟） | 多久没有心跳算死了；上限 7 天 |
//! | `ROOSTBOT_RUN_HEARTBEAT_SECS` | 30 | 心跳间隔；自动夹到租约的 1/3 以内 |
//! | `ROOSTBOT_SSE_HEARTBEAT_SECS` | 10 | 模型/工具静默多久发一帧 SSE `heartbeat`；`0`/`off` 关闭 |
//!
//! **一条 ticker 干两件事**（issue #196）：SSE 内容心跳与数据库续租共用
//! [`RunHeartbeat`] 的同一个定时器（取两者中更短的间隔），只在静默超过阈值时
//! 才广播 `heartbeat` 帧；关闭时 ticker 回到租约心跳间隔，行为与加心跳之前一致。
//! 前端投影忽略未知的 `heartbeat` 类型（不渲染成消息），但字节到达会重置
//! `watchStreamSilence`，长调用因此不会被误判成断流。
//!
//! 租约下限 60s、上限 7 天、心跳下限 5s：配置写错（0 / 非数字 / 过短 / 超大）
//! 退回默认或夹进区间。下限避免手滑误杀长回合；上限避免
//! `ROOSTBOT_RUN_LEASE_SECS=u64::MAX` 在 `TimeDelta::seconds` 里把进程打崩
//! （chrono 0.4 的上限是 `i64::MAX / 1000` 秒，`i64::MAX` 会 panic）。
//! 语义与误杀风险见 `docs/design/run-recovery.md`。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use roostbot_agent::cancel::{CancelFlag, CancelReason};
use roostbot_core::{RunId, TurnId};
use roostbot_protocol::Notification;
use roostbot_store::{ReapedRun, StoreError, ThreadStore};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::runs::RunHub;
use crate::state::AppState;

/// 租约时长（秒）：多久没有心跳就把 running 行判死。
pub const LEASE_ENV_KEY: &str = "ROOSTBOT_RUN_LEASE_SECS";
/// 默认租约：15 分钟（issue #55 要求 ≥ 900s）。
pub const DEFAULT_LEASE_SECS: u64 = 900;
/// 租约下限：再短就会误杀正常的慢工具（`code_exec` 单次上限 300s）。
pub const MIN_LEASE_SECS: u64 = 60;
/// 租约上限：7 天。再长只是让崩溃的线程多卡着；更关键的是
/// `u64::MAX` 经 `i64::try_from(...).unwrap_or(i64::MAX)` 会喂给
/// `TimeDelta::seconds`，chrono 在超过 `i64::MAX / 1000` 秒时 panic，
/// server / worker 启动读配置就会死。
pub const MAX_LEASE_SECS: u64 = 7 * 24 * 60 * 60;

/// 心跳间隔（秒）。
pub const HEARTBEAT_ENV_KEY: &str = "ROOSTBOT_RUN_HEARTBEAT_SECS";
/// 默认心跳：30 秒（最坏情况一个租约窗口写 30 次，成本可忽略）。
pub const DEFAULT_HEARTBEAT_SECS: u64 = 30;
/// 心跳下限：再密只是白打数据库。
pub const MIN_HEARTBEAT_SECS: u64 = 5;

/// SSE 内容心跳间隔（秒，issue #196）。
pub const SSE_HEARTBEAT_ENV_KEY: &str = "ROOSTBOT_SSE_HEARTBEAT_SECS";
/// 默认：10 秒。比浏览器/反代常见的 30–60s idle timeout 短，留够丢两拍的余量。
pub const DEFAULT_SSE_HEARTBEAT_SECS: u64 = 10;
/// 下限：1 秒（再密只是白占带宽）。
pub const MIN_SSE_HEARTBEAT_SECS: u64 = 1;

/// SSE 内容心跳的进程配置。`interval = None` = 关闭（`ROOSTBOT_SSE_HEARTBEAT_SECS=0`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SseHeartbeat {
    interval: Option<Duration>,
}

impl Default for SseHeartbeat {
    fn default() -> Self {
        Self {
            interval: Some(Duration::from_secs(DEFAULT_SSE_HEARTBEAT_SECS)),
        }
    }
}

impl SseHeartbeat {
    /// 显式关闭（测试 / 只想续租的部署）。
    #[must_use]
    pub const fn disabled() -> Self {
        Self { interval: None }
    }

    /// 从进程环境读取。缺省 / 非法 → 默认 10s；`0` / `off` / `false` → 关闭；
    /// 小于下限 → 抬到 1s。配置错误不该让进程起不来。
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// 从任意取值函数读取（测试注入用）。
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let Some(raw) = lookup(SSE_HEARTBEAT_ENV_KEY) else {
            return Self::default();
        };
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("false") || raw == "0" {
            return Self::disabled();
        }
        match raw.parse::<u64>() {
            Ok(secs) if secs >= MIN_SSE_HEARTBEAT_SECS => Self {
                interval: Some(Duration::from_secs(secs)),
            },
            // 0 已在上面处理；其它低于下限的整数抬到下限。
            Ok(_) => Self {
                interval: Some(Duration::from_secs(MIN_SSE_HEARTBEAT_SECS)),
            },
            Err(_) => Self::default(),
        }
    }

    /// 心跳间隔；`None` = 关闭。
    #[must_use]
    pub const fn interval(&self) -> Option<Duration> {
        self.interval
    }
}

/// 一回合最近的"真正发了一帧"时刻。
///
/// `HubSink` 每写出一条通知就 [`Self::touch`]；心跳任务只读 [`Self::idle`]，
/// 所以模型持续输出时不会额外发心跳。锁-free：每帧一次 relaxed 原子写。
#[derive(Debug)]
pub struct StreamActivity {
    started: Instant,
    last_ms: AtomicU64,
    // 与心跳广播互斥：终态帧不能被已经开始检查的心跳超车。
    closed: std::sync::Mutex<bool>,
}

impl StreamActivity {
    #[must_use]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            last_ms: AtomicU64::new(0),
            closed: std::sync::Mutex::new(false),
        }
    }

    pub(crate) fn close(&self) {
        *self.closed.lock().expect("活动锁未被毒化") = true;
    }

    /// 终态之后是否已经关闭（测试断言用；运行时直接读字段）。
    #[cfg(test)]
    #[must_use]
    pub fn is_closed(&self) -> bool {
        *self.closed.lock().expect("活动锁未被毒化")
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// 有一帧真正进入了广播通道（心跳帧本身不调用它）。
    pub fn touch(&self) {
        self.last_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    /// 距离最近一帧过了多久；从没发过帧时从 [`Self::new`] 起算。
    #[must_use]
    pub fn idle(&self) -> Duration {
        Duration::from_millis(
            self.now_ms()
                .saturating_sub(self.last_ms.load(Ordering::Relaxed)),
        )
    }
}

impl Default for StreamActivity {
    fn default() -> Self {
        Self::new()
    }
}

/// 内容心跳的接线：发到哪个 run、用哪个 turn、间隔多久、怎么判断静默。
#[derive(Debug, Clone)]
pub struct ContentHeartbeat {
    pub hub: RunHub,
    pub turn_id: TurnId,
    pub every: Duration,
    pub activity: Arc<StreamActivity>,
}

impl ContentHeartbeat {
    /// `every` 会被抬到至少 1 毫秒（`tokio::time::interval` 不接受 0）。
    #[must_use]
    pub fn new(
        hub: RunHub,
        turn_id: TurnId,
        every: Duration,
        activity: Arc<StreamActivity>,
    ) -> Self {
        Self {
            hub,
            turn_id,
            every: every.max(Duration::from_millis(1)),
            activity,
        }
    }
}

/// 一次解析好的租约参数。两个进程（server / worker）各自从环境读一次就够。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLease {
    lease_secs: u64,
    heartbeat_secs: u64,
}

impl Default for RunLease {
    fn default() -> Self {
        Self {
            lease_secs: DEFAULT_LEASE_SECS,
            heartbeat_secs: DEFAULT_HEARTBEAT_SECS,
        }
    }
}

impl RunLease {
    /// 显式指定（测试 / 将来接配置中心）。下限不夹：调用方明确知道自己要多短。
    /// 上限夹到 [`MAX_LEASE_SECS`]，避免 [`Self::lease`] 在 chrono 里 panic。
    #[must_use]
    pub const fn new(lease_secs: u64, heartbeat_secs: u64) -> Self {
        Self {
            lease_secs: clamp_lease_secs(lease_secs),
            heartbeat_secs,
        }
    }

    /// 从进程环境读取。非法值退回默认，过短抬到下限，超大夹到 7 天
    /// （配置错误不该让进程起不来，也不该让整批长回合被误杀）。
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// 从任意取值函数读取（测试注入用，不污染真实环境变量）。
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let lease_secs = clamp_lease_secs(parse_secs(
            lookup(LEASE_ENV_KEY).as_deref(),
            DEFAULT_LEASE_SECS,
            MIN_LEASE_SECS,
        ));
        // 心跳必须明显短于租约：否则"还活着"的回合会在两次心跳之间被判死。
        // 1/3 是经验值：允许连续丢两拍而不影响租约。
        let heartbeat_ceiling = (lease_secs / 3).max(MIN_HEARTBEAT_SECS);
        let heartbeat_secs = parse_secs(
            lookup(HEARTBEAT_ENV_KEY).as_deref(),
            DEFAULT_HEARTBEAT_SECS,
            MIN_HEARTBEAT_SECS,
        )
        .min(heartbeat_ceiling);
        Self {
            lease_secs,
            heartbeat_secs,
        }
    }

    /// 租约时长。
    ///
    /// 先夹到 [`MAX_LEASE_SECS`] 再用 `try_seconds`：直接 `TimeDelta::seconds(i64::MAX)`
    /// 会 panic，启动期读到 `u64::MAX` 不能把进程打死。7 天也远小于
    /// `DateTime - TimeDelta` 会溢出的范围，[`Self::cutoff_at`] 因此安全。
    #[must_use]
    pub fn lease(&self) -> TimeDelta {
        let secs =
            i64::try_from(clamp_lease_secs(self.lease_secs)).expect("MAX_LEASE_SECS 放得进 i64");
        TimeDelta::try_seconds(secs).expect("MAX_LEASE_SECS 在 TimeDelta 范围内")
    }

    /// 心跳间隔（tokio 定时器用）。
    #[must_use]
    pub fn heartbeat(&self) -> Duration {
        Duration::from_secs(self.heartbeat_secs)
    }

    /// 清扫的判定点：`心跳 / started_at < 这个时间` 的 running 行算死了。
    #[must_use]
    pub fn cutoff_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now - self.lease()
    }
}

/// `"900"` → 900；缺失 / 非法 → `default`；比下限小 → `min`。上限由 [`clamp_lease_secs`] 另做。
fn parse_secs(raw: Option<&str>, default: u64, min: u64) -> u64 {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .map_or(default, |secs| secs.max(min))
}

/// 超过 7 天的租约夹回 [`MAX_LEASE_SECS`]。短于下限的值留给调用方处理
/// （环境解析先抬到 [`MIN_LEASE_SECS`]；[`RunLease::new`] 保留显式的短租约）。
const fn clamp_lease_secs(secs: u64) -> u64 {
    if secs > MAX_LEASE_SECS {
        MAX_LEASE_SECS
    } else {
        secs
    }
}

/// 清扫一次：收口心跳过期的 running run，并在日志里留一条（谁、哪条线程、哪个回合）。
///
/// `now` 显式传入而不是内部取 `Utc::now()`：后台任务与测试要对同一个时刻判定，
/// 否则"边界"只能靠 sleep 去猜。
///
/// 返回被收口的 run；空表 = 没有可收口的行（正常情况）。
pub async fn reap_stale(
    state: &AppState,
    now: DateTime<Utc>,
    lease: TimeDelta,
) -> Result<Vec<ReapedRun>, StoreError> {
    let reaped = state.stores.thread.reap_stale_runs(now, lease).await?;
    for run in &reaped {
        tracing::warn!(
            run_id = %run.run_id,
            thread_id = %run.thread_id,
            turn_id = ?run.turn_id,
            "崩溃恢复：收口心跳过期的 running run（线程已可再起回合）"
        );
    }
    // issue #81：被收口的 run 可能是某个已 park 父回合在等的子代理。存储层
    // 已在同一个事务里把 `run_waits` 置 `ready`；这里立刻唤醒一次，免得
    // 父回合等到 worker 的下一拍（API-only 部署没有 worker）。
    if !reaped.is_empty() {
        match crate::run_waits::wake_ready_waits(state, Utc::now(), "run-reaper").await {
            Ok(woken) if woken > 0 => {
                tracing::info!(woken, "崩溃恢复：唤醒等待子代理终态的父回合");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "崩溃恢复唤醒 run_waits 失败（worker 会重试）");
            }
        }
    }
    Ok(reaped)
}

/// [`reap_stale`] 的便捷形式：判定点取当前时刻。
///
/// 启动清扫 / 定时任务用它；测试用 [`reap_stale`] 传显式的 `now`。
pub async fn reap_stale_now(
    state: &AppState,
    lease: TimeDelta,
) -> Result<Vec<ReapedRun>, StoreError> {
    reap_stale(state, Utc::now(), lease).await
}

/// 一个回合的心跳任务。随 `spawn_run` 起、在终态落库前 [`Self::finish`]、
/// 落库后 [`Self::stop`]。
///
/// 只做一件事：定期续租；拿不到租约时**取消在飞的引擎**（fencing）。它不写
/// 历史、不改状态——终态仍然只有 `TurnFinished` 一个写手（除非被清扫抢先）。
#[derive(Debug)]
pub struct RunHeartbeat {
    stop: Option<oneshot::Sender<()>>,
    /// 引擎已经跑完、正在收尾。此后心跳拿到的 `false` 是"自己刚写完终态"，
    /// 不是被人收口，不能反过来取消（那会在每个正常回合末尾打一条假 fencing 日志）。
    ending: Arc<std::sync::atomic::AtomicBool>,
    task: JoinHandle<()>,
}

impl RunHeartbeat {
    /// 起一个只续租的心跳任务（内容心跳关闭）。
    ///
    /// `every` 会被抬到至少 1 毫秒（`tokio::time::interval` 不接受 0；
    /// 正常配置由 [`RunLease::from_env`] 保证 ≥ 5 秒）。
    #[must_use]
    pub fn spawn(
        store: Arc<dyn ThreadStore>,
        run_id: RunId,
        every: Duration,
        fencing: Arc<CancelFlag>,
    ) -> Self {
        Self::spawn_with_content(store, run_id, every, fencing, None)
    }

    /// 起一个心跳任务：数据库续租 +（可选）SSE 内容心跳。
    ///
    /// 只有**一条 ticker**：间隔取租约心跳与内容心跳中更短的那个，每拍检查
    /// 是否需要续租、是否需要发心跳。这样不会出现两条独立定时器互相追着写。
    /// `content = None` 时与 [`Self::spawn`] 完全一致。
    #[must_use]
    pub fn spawn_with_content(
        store: Arc<dyn ThreadStore>,
        run_id: RunId,
        every: Duration,
        fencing: Arc<CancelFlag>,
        content: Option<ContentHeartbeat>,
    ) -> Self {
        use futures_util::{
            FutureExt,
            future::{Fuse, FusedFuture},
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        let every = every.max(Duration::from_millis(1));
        // 内容心跳比续租更密时，ticker 跟着更密；续租按 `every` 自己节流。
        let tick = content
            .as_ref()
            .map_or(every, |content| every.min(content.every));
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let ending = Arc::new(AtomicBool::new(false));
        let task_ending = ending.clone();
        let task = tokio::spawn(async move {
            // 续租的计时起点：必须早于 ticker 创建，否则第一拍可能比 `every`
            // 早几微秒，被节流掉而多等一整拍。
            let started = Instant::now();
            let mut ticker = tokio::time::interval(tick);
            // 某一拍慢了（数据库抖动 / 调度延迟）不要补发一串，直接从现在重新计时。
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // 第一拍是立即返回的：跳过它。租约起点由 `started_at` 兜底（迁移 0046），
            // 立刻写一次心跳只是多一次无意义的往返。
            ticker.tick().await;
            // 续租的节流点：ticker 可能比 `every` 更密（内容心跳需要）。
            let mut last_db = started;
            let mut last_content = started;
            let mut renewal = Fuse::terminated();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    result = &mut renewal, if !renewal.is_terminated() => {
                        match result {
                            Ok(true) => {}
                            Ok(false) if task_ending.load(Ordering::Relaxed) => {
                                // 刚写完终态：租约已经不需要了，正常退出。
                                tracing::debug!(%run_id, "回合已收尾，心跳退出");
                                break;
                            }
                            Ok(false) => {
                                // 这一行已经不是 running，而且不是我们自己收的尾：
                                // 清扫抢先收口了。继续写就是在写一个已经结束的回合。
                                tracing::warn!(
                                    %run_id,
                                    "run 已不在 running：撤销租约并停止在飞引擎（fencing）"
                                );
                                fencing.cancel_with(CancelReason::Timeout);
                                break;
                            }
                            Err(err) => tracing::warn!(
                                %run_id,
                                error = %err,
                                "回合心跳写入失败（租约仍按上一次心跳计时）"
                            ),
                        }
                    },
                    _ = ticker.tick() => {
                        if last_db.elapsed() >= every && renewal.is_terminated() {
                            last_db = Instant::now();
                            renewal = store.heartbeat_run(run_id).fuse();
                        }
                        // 内容心跳：只在模型/工具静默够久、且回合还在收尾前才发。
                        // 引擎已经结束时不再往流里加帧（终态帧才是流的最后一条）。
                        if let Some(content) = content.as_ref()
                            && !task_ending.load(Ordering::Relaxed)
                            && last_content.elapsed() >= content.every
                            && content.activity.idle() >= content.every
                        {
                            let closed = content.activity.closed.lock().expect("活动锁未被毒化");
                            if *closed {
                                continue;
                            }
                            // 瞬时帧：只进实时通道，不进回放缓冲 / 不占保留额度 /
                            // 不推进 seq（PR #213 review）。
                            content.hub.emit_transient(
                                run_id,
                                Notification::Heartbeat {
                                    turn_id: content.turn_id,
                                    ts: Utc::now().timestamp_millis(),
                                },
                            );
                            last_content = Instant::now();
                        }
                    },
                }
            }
        });
        Self {
            stop: Some(stop_tx),
            ending,
            task,
        }
    }

    /// 引擎已结束、开始收尾。此后心跳写不进去只表示"回合已经结束"，不再触发取消。
    pub fn finish(&self) {
        self.ending
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// 停心跳并等它退出。
    ///
    /// 心跳卡在数据库上时最多等 5 秒就放弃这一拍：终态已经落库，收尾不该被
    /// 可观测性拖住。
    pub async fn stop(self) {
        let Self { stop, mut task, .. } = self;
        if let Some(stop) = stop {
            let _ = stop.send(());
        }
        if tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::Utc;
    use roostbot_agent::cancel::{CancelFlag, Cancellation};
    use roostbot_core::{RunId, ThreadId, WorkspaceId};
    use roostbot_protocol::Thread;
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_store::MemoryThreadStore;

    use super::*;

    fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn defaults_are_long_enough_for_long_tools() {
        let lease = RunLease::from_lookup(|_| None);
        assert_eq!(lease.lease_secs, 900, "默认租约必须 ≥ 900s");
        assert_eq!(lease.heartbeat_secs, 30);
        assert_eq!(lease.lease(), TimeDelta::minutes(15));
        assert_eq!(lease.heartbeat(), Duration::from_secs(30));
    }

    #[test]
    fn env_values_are_honoured() {
        let lease = RunLease::from_lookup(lookup(&[
            (LEASE_ENV_KEY, "1800"),
            (HEARTBEAT_ENV_KEY, "60"),
        ]));
        assert_eq!(lease.lease_secs, 1_800);
        assert_eq!(lease.heartbeat_secs, 60);
    }

    #[test]
    fn heartbeat_is_clamped_to_a_third_of_the_lease() {
        let lease = RunLease::from_lookup(lookup(&[
            (LEASE_ENV_KEY, "300"),
            (HEARTBEAT_ENV_KEY, "600"),
        ]));
        assert_eq!(lease.lease_secs, 300);
        assert_eq!(
            lease.heartbeat_secs, 100,
            "心跳必须明显短于租约，否则活着的回合会在两拍之间被判死"
        );
    }

    #[test]
    fn misconfiguration_falls_back_or_clamps() {
        let missing = RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "abc")]));
        assert_eq!(missing.lease_secs, DEFAULT_LEASE_SECS, "非数字退回默认");

        let negative = RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "-1")]));
        assert_eq!(
            negative.lease_secs, DEFAULT_LEASE_SECS,
            "负数不是 u64，退回默认"
        );

        let blank = RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "  ")]));
        assert_eq!(blank.lease_secs, DEFAULT_LEASE_SECS, "空白退回默认");

        let too_short =
            RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "1"), (HEARTBEAT_ENV_KEY, "0")]));
        assert_eq!(too_short.lease_secs, MIN_LEASE_SECS, "过短的租约抬到下限");
        assert_eq!(
            too_short.heartbeat_secs, MIN_HEARTBEAT_SECS,
            "0/过短的心跳抬到下限"
        );
        // 非法配置也必须能算出租约，不能在 TimeDelta 里 panic。
        let _ = too_short.lease();
        let _ = too_short.cutoff_at(Utc::now());
    }

    #[test]
    fn oversized_lease_is_clamped_to_seven_days() {
        let max = RunLease::from_lookup(|key| (key == LEASE_ENV_KEY).then(|| u64::MAX.to_string()));
        assert_eq!(max.lease_secs, MAX_LEASE_SECS);
        assert_eq!(max.lease(), TimeDelta::days(7));
        let now = Utc::now();
        assert_eq!(
            max.cutoff_at(now),
            now - TimeDelta::days(7),
            "夹过的租约从 now 减去不能溢出"
        );

        let padded = RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "  604801  ")]));
        assert_eq!(padded.lease_secs, MAX_LEASE_SECS, "刚超过 7 天也夹住");

        let exact = RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "604800")]));
        assert_eq!(exact.lease_secs, MAX_LEASE_SECS, "正好 7 天保留");

        let under = RunLease::from_lookup(lookup(&[(LEASE_ENV_KEY, "604799")]));
        assert_eq!(under.lease_secs, 604_799, "上限之内不夹");

        let both = RunLease::from_lookup(|key| {
            (key == LEASE_ENV_KEY || key == HEARTBEAT_ENV_KEY).then(|| u64::MAX.to_string())
        });
        assert_eq!(both.lease_secs, MAX_LEASE_SECS);
        assert_eq!(
            both.heartbeat_secs,
            MAX_LEASE_SECS / 3,
            "心跳跟着夹过的租约，不能留在 u64::MAX"
        );

        let constructed = RunLease::new(u64::MAX, 30);
        assert_eq!(constructed.lease_secs, MAX_LEASE_SECS);
        assert_eq!(constructed.lease(), TimeDelta::days(7));
        assert_eq!(constructed.heartbeat(), Duration::from_secs(30));
    }

    #[test]
    fn cutoff_is_now_minus_lease() {
        let now = Utc::now();
        let lease = RunLease::new(900, 30);
        assert_eq!(lease.cutoff_at(now), now - TimeDelta::minutes(15));
    }

    /// issue #196：内容心跳可配置，`0` / `off` 关闭，非法值退回默认。
    #[test]
    fn sse_heartbeat_is_configurable_and_can_be_disabled() {
        assert_eq!(
            SseHeartbeat::from_lookup(|_| None).interval(),
            Some(Duration::from_secs(DEFAULT_SSE_HEARTBEAT_SECS)),
            "默认 10s（比常见的 30–60s idle timeout 短）"
        );
        assert_eq!(
            SseHeartbeat::from_lookup(lookup(&[(SSE_HEARTBEAT_ENV_KEY, "3")])).interval(),
            Some(Duration::from_secs(3))
        );
        for off in ["0", "off", "false", " OFF "] {
            assert_eq!(
                SseHeartbeat::from_lookup(|key| {
                    (key == SSE_HEARTBEAT_ENV_KEY).then(|| off.to_owned())
                })
                .interval(),
                None,
                "{off:?} 应关闭内容心跳"
            );
        }
        assert_eq!(
            SseHeartbeat::from_lookup(lookup(&[(SSE_HEARTBEAT_ENV_KEY, "abc")])).interval(),
            Some(Duration::from_secs(DEFAULT_SSE_HEARTBEAT_SECS)),
            "非法值退回默认"
        );
        assert_eq!(SseHeartbeat::disabled().interval(), None);
    }

    /// issue #196：静默够久才发内容心跳；持续有帧时一拍都不发。
    ///
    /// 用真实的 tokio 定时器与内存帧总线，覆盖"同一条 ticker 里续租 + 内容心跳"
    /// 的接线；续租间隔更短，用来验证内容心跳不会随每一拍重复。
    #[tokio::test]
    async fn content_heartbeat_fires_after_silence_and_not_while_frames_flow() {
        // TCP 已监听但不响应 PG 握手：续租会一直等待，SSE 仍须按自己的节奏发帧。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(
                sqlx::postgres::PgConnectOptions::new_without_pgpass()
                    .host("127.0.0.1")
                    .port(listener.local_addr().unwrap().port()),
            );
        let store = Arc::new(roostbot_store::PgThreadStore::new(pool));
        let thread_id = ThreadId::now();
        let run_id = RunId::now();
        let hub = crate::runs::Runs::new();
        hub.open(thread_id, run_id);
        let mut rx = hub
            .subscribe(run_id, None)
            .expect("刚打开的 run 可订阅")
            .live;
        let activity = Arc::new(StreamActivity::new());
        let heartbeat = RunHeartbeat::spawn_with_content(
            store,
            run_id,
            Duration::from_millis(10),
            Arc::new(CancelFlag::new()),
            Some(ContentHeartbeat::new(
                hub.clone(),
                TurnId::now(),
                Duration::from_millis(100),
                activity.clone(),
            )),
        );

        let (_pending_db, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .expect("续租应已开始连接")
            .unwrap();
        // 持续有帧（每 5ms touch 一次）→ 不应出现心跳。
        let active_until = Instant::now() + Duration::from_millis(350);
        while Instant::now() < active_until {
            activity.touch();
            if let Ok(Ok(frame)) = tokio::time::timeout(Duration::from_millis(5), rx.recv()).await {
                assert!(
                    !matches!(frame.notification, Notification::Heartbeat { .. }),
                    "有帧流动时不该额外发心跳"
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 停止产出 → 下一个 tick 就应发出 `heartbeat`。
        let mut heartbeat_frame = None;
        for _ in 0..40 {
            match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                Ok(Ok(frame)) if matches!(frame.notification, Notification::Heartbeat { .. }) => {
                    heartbeat_frame = Some(frame);
                    break;
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => panic!("心跳订阅中断：{err}"),
                Err(_) => {}
            }
        }
        let frame = heartbeat_frame.expect("静默超过阈值后必须收到 heartbeat 帧");
        assert_eq!(frame.run_id, run_id);
        assert_eq!(frame.thread_id, thread_id);
        // PR #213 review：心跳是瞬时帧——不推进 seq（还没有真实帧时复用 0），
        // 也不进回放缓冲。
        assert_eq!(frame.seq, 0, "没有真实帧时心跳不分配序号");
        assert!(
            hub.subscribe(run_id, Some(0))
                .expect("通道还在")
                .replay
                .is_empty(),
            "心跳不进回放缓冲"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err()
        );
        activity.close();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err()
        );
        heartbeat.stop().await;
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        condition()
    }

    /// 心跳真的把时间往前推了，且租约被收口之后会 fencing 取消在飞回合。
    #[tokio::test]
    async fn heartbeat_extends_the_lease_and_fences_after_reaping() {
        let store = Arc::new(MemoryThreadStore::new());
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-heartbeat",
            )
            .await
            .expect("建线程");
        let run_id = RunId::now();
        store.begin_run(thread_id, run_id).await.expect("占住线程");
        let started = CancelFlag::new();
        let fencing = Arc::new(started.clone());

        let heartbeat =
            RunHeartbeat::spawn(store.clone(), run_id, Duration::from_millis(10), fencing);
        let first = store
            .last_heartbeat(thread_id)
            .expect("begin_run 写了租约起点");
        assert!(
            wait_for(|| store.last_heartbeat(thread_id).is_some_and(|at| at > first)).await,
            "心跳必须把 heartbeat_at 往前推"
        );

        // 清扫收口这一行：心跳下一拍就会拿到 `false` → fencing 取消引擎。
        let reaped = store
            .reap_stale_runs(Utc::now() + TimeDelta::minutes(16), TimeDelta::minutes(15))
            .await
            .expect("清扫");
        assert_eq!(reaped.len(), 1);
        assert!(
            wait_for(|| started.is_cancelled()).await,
            "被清扫的 run 必须取消在飞引擎（否则两个写手）"
        );
        heartbeat.stop().await;
    }

    /// 终态落库之后心跳自行退出，且**不**取消一个正常结束的回合
    /// （否则每个成功回合末尾都会有一条假 fencing）。
    #[tokio::test]
    async fn finished_heartbeat_does_not_fence_the_completed_run() {
        let store = Arc::new(MemoryThreadStore::new());
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-heartbeat",
            )
            .await
            .expect("建线程");
        let run_id = RunId::now();
        let turn_id = roostbot_core::TurnId::now();
        store.begin_run(thread_id, run_id).await.expect("占住线程");
        store
            .append(
                thread_id,
                roostbot_store::ThreadEvent::TurnStarted(roostbot_protocol::Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: roostbot_protocol::TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");

        let flag = CancelFlag::new();
        let heartbeat = RunHeartbeat::spawn(
            store.clone(),
            run_id,
            Duration::from_millis(10),
            Arc::new(flag.clone()),
        );
        // 引擎跑完 → 先标记收尾 → 写终态。心跳即使随后拿到 `false` 也不该取消。
        heartbeat.finish();
        store
            .append(
                thread_id,
                roostbot_store::ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status: roostbot_protocol::TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("写终态");
        tokio::time::sleep(Duration::from_millis(60)).await;
        heartbeat.stop().await;
        assert!(
            !flag.is_cancelled(),
            "自己收的尾不能触发 fencing（那是每个正常回合都会踩的假告警）"
        );
    }
}

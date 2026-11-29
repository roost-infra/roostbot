//! 进程内的 [`FrameBus`] 实现 + 面向调用方的 [`Runs`] 句柄。
//!
//! 一个 run 一个广播通道：SSE 连接订阅它，引擎往它写。回合结束后通道关闭，
//! 流自然结束（晚到的订阅者得到 404，应当去 `GET /threads/{id}` 取历史）。
//!
//! 这不是持久化——真相在 `items` 表（ADR 0003）。这里是**传输层**。
//! 多 worker 时换 `NatsFrameBus` / `RedisFrameBus`，契约见 [`crate::frame_bus`]。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Frame, Notification};
use tokio::sync::broadcast;

use crate::frame_bus::{FrameBus, FrameSubscription, FramesError, FramesSettings};
use crate::stream_metrics::StreamMetrics;

/// 广播缓冲：够客户端慢一拍而不丢帧；再多说明客户端已经跟不上了。
const CHANNEL_CAPACITY: usize = 256;
/// 回合结束后通道再保留多久：这段时间内连进来的客户端仍可**回放**已发出的帧。
const RETAIN_AFTER_FINISH: Duration = Duration::from_secs(300);
/// 每个 run 保留的帧上限（超出后只保证"最后 N 帧"可回放）。
const MAX_RETAINED_FRAMES: usize = 10_000;
/// 超过这个时间仍未结束的通道视为泄漏，创建新 run 时顺手清掉。
const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);
/// 进程内暂存的回合指标条数上限（指标不是持久化，只有最近这些可读）。
const MAX_RETAINED_METRICS: usize = 1_024;
/// 回合指标在内存里保留多久（与帧通道的保留期同量级）。
const METRICS_RETAIN: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug)]
struct Entry {
    thread_id: ThreadId,
    sender: broadcast::Sender<Frame>,
    /// 已发出的帧：支持 `after` / `Last-Event-ID` 回放。
    frames: Vec<Frame>,
    created_at: Instant,
}

/// 进程内实现：`tokio::broadcast` 扇出 + 每 run 一个回放缓冲。
#[derive(Debug, Clone, Default)]
pub struct MemoryFrameBus {
    inner: Arc<Mutex<HashMap<RunId, Entry>>>,
}

impl MemoryFrameBus {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 清掉长期未关闭的通道（回合卡死时的兜底）。
    fn sweep(&self) {
        let mut inner = self.inner.lock().expect("run 表锁未被毒化");
        inner.retain(|_, entry| entry.created_at.elapsed() < STALE_AFTER);
    }
}

impl FrameBus for MemoryFrameBus {
    fn open(&self, thread_id: ThreadId, run_id: RunId) {
        self.sweep();
        let (sender, _) = broadcast::channel(CHANNEL_CAPACITY);
        self.inner.lock().expect("run 表锁未被毒化").insert(
            run_id,
            Entry {
                thread_id,
                sender,
                frames: Vec::new(),
                created_at: Instant::now(),
            },
        );
    }

    fn emit(&self, run_id: RunId, frame: Frame) {
        self.emit_live(run_id, frame.notification);
    }

    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        let mut inner = self.inner.lock().expect("run 表锁未被毒化");
        let entry = inner.get_mut(&run_id)?;
        let seq = entry
            .frames
            .last()
            .map_or(1, |frame| frame.seq.saturating_add(1));
        let frame = Frame::new(run_id, entry.thread_id, seq, notification);
        if entry.frames.len() >= MAX_RETAINED_FRAMES {
            entry.frames.remove(0);
        }
        entry.frames.push(frame.clone());
        let _ = entry.sender.send(frame.clone());
        Some(frame)
    }

    /// 瞬时帧（内容心跳）：只 `sender.send`，不 push 进 `frames`、不占
    /// `MAX_RETAINED_FRAMES`、不推进 seq。
    ///
    /// 复用最后一条真实帧的游标（还没有真实帧时为 0）：心跳不需要也不能被
    /// `Last-Event-ID` 恢复，复用游标保证重连客户端不会因心跳跳过真实帧。
    fn emit_transient(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        let inner = self.inner.lock().expect("run 表锁未被毒化");
        let entry = inner.get(&run_id)?;
        let seq = entry.frames.last().map_or(0, |frame| frame.seq);
        let frame = Frame::new(run_id, entry.thread_id, seq, notification);
        let _ = entry.sender.send(frame.clone());
        Some(frame)
    }

    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription> {
        let inner = self.inner.lock().expect("run 表锁未被毒化");
        let entry = inner.get(&run_id)?;
        // 先订阅再取回放：反过来的话，两步之间发出的帧会丢。
        let live = entry.sender.subscribe();
        let replay: Vec<Frame> = entry
            .frames
            .iter()
            .filter(|frame| after.is_none_or(|seq| frame.seq > seq))
            .cloned()
            .collect();
        Some(FrameSubscription { replay, live })
    }

    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId> {
        self.inner
            .lock()
            .expect("run 表锁未被毒化")
            .iter()
            .filter(|(_, entry)| entry.thread_id == thread_id)
            .max_by_key(|(_, entry)| entry.created_at)
            .map(|(run_id, _)| *run_id)
    }

    fn retire_later(&self, run_id: RunId) {
        let bus = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RETAIN_AFTER_FINISH).await;
            bus.remove(run_id);
        });
    }

    fn remove(&self, run_id: RunId) {
        self.inner.lock().expect("run 表锁未被毒化").remove(&run_id);
    }

    fn len(&self) -> usize {
        self.inner.lock().expect("run 表锁未被毒化").len()
    }
}

/// 应用层持有的总线句柄。
///
/// 调用方只认这个名字（`AppState.runs`），**不关心**背后是内存还是 NATS。
/// `RunHub` 是它的旧名，保留别名让既有 `use crate::runs::RunHub` 不变。
///
/// 除广播通道外还暂存**已结束回合的流式指标**（[`StreamMetrics`]）：这批不暴露
/// HTTP（协议改动留给下一批），但回合结束后要能在进程内读到，测试与后续接口共用
/// 这一个入口。指标是瞬时数据，条数与时长都有上限，**不是持久化**。
#[derive(Clone)]
pub struct Runs {
    bus: Arc<dyn FrameBus>,
    metrics: Arc<Mutex<MetricsLog>>,
}

/// 已结束回合的指标环（按写入顺序，超出上限丢最旧的）。
#[derive(Debug, Default)]
struct MetricsLog {
    entries: VecDeque<(Instant, RunId, StreamMetrics)>,
}

impl std::fmt::Debug for Runs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let metrics_cached = self.metrics.lock().expect("指标表锁未被毒化").entries.len();
        formatter
            .debug_struct("Runs")
            .field("in_flight", &self.bus.len())
            .field("metrics_cached", &metrics_cached)
            .finish()
    }
}

impl Default for Runs {
    fn default() -> Self {
        Self::new()
    }
}

impl Runs {
    /// 按部署配置构造（启动期调用，连不上就快速失败）。
    ///
    /// # Errors
    /// 后端未实现 / 连不上 / 配置缺失。
    pub async fn from_settings(settings: &FramesSettings) -> Result<Self, FramesError> {
        use roostbot_core::settings::FramesBackend;

        match settings.backend {
            FramesBackend::Memory => Ok(Self::new()),
            FramesBackend::Redis => {
                let url = settings.url.as_deref().ok_or_else(|| {
                    FramesError::Config("redis 后端缺少 ROOSTBOT_FRAMES_URL".to_owned())
                })?;
                Ok(Self::with_bus(roostbot_frame_redis::connect(url).await?))
            }
            FramesBackend::Nats => {
                let url = settings.url.as_deref().ok_or_else(|| {
                    FramesError::Config("nats 后端缺少 ROOSTBOT_FRAMES_URL".to_owned())
                })?;
                Ok(Self::with_bus(roostbot_frame_nats::connect(url).await?))
            }
        }
    }

    /// 进程内实现（默认）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            bus: Arc::new(MemoryFrameBus::new()),
            metrics: Arc::new(Mutex::new(MetricsLog::default())),
        }
    }

    /// 注入任意实现（NATS / Redis / 测试替身）。
    #[must_use]
    pub fn with_bus(bus: Arc<dyn FrameBus>) -> Self {
        Self {
            bus,
            metrics: Arc::new(Mutex::new(MetricsLog::default())),
        }
    }

    /// 底层总线（测试替身断言用）。
    #[must_use]
    pub fn bus(&self) -> &Arc<dyn FrameBus> {
        &self.bus
    }

    pub fn open(&self, thread_id: ThreadId, run_id: RunId) {
        self.bus.open(thread_id, run_id);
    }

    pub fn emit(&self, run_id: RunId, frame: Frame) {
        self.bus.emit(run_id, frame);
    }

    pub fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        self.bus.emit_live(run_id, notification)
    }

    /// 发一条瞬时帧（内容心跳）：只进实时通道，不回放、不占保留额度、不推进 seq。
    pub fn emit_transient(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        self.bus.emit_transient(run_id, notification)
    }

    #[must_use]
    pub fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription> {
        self.bus.subscribe(run_id, after)
    }

    #[must_use]
    pub fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId> {
        self.bus.latest_for_thread(thread_id)
    }

    pub fn retire_later(&self, run_id: RunId) {
        self.bus.retire_later(run_id);
    }

    pub fn remove(&self, run_id: RunId) {
        self.bus.remove(run_id);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bus.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bus.is_empty()
    }

    /// 暂存一个**已结束**回合的流式指标（回合结束日志之后调用）。
    ///
    /// 先按时间淘汰旧条目再压入；条数与保留时长都有上限，所以这不会成为内存泄漏点。
    pub fn record_stream_metrics(&self, run_id: RunId, metrics: StreamMetrics) {
        let now = Instant::now();
        let mut log = self.metrics.lock().expect("指标表锁未被毒化");
        log.entries.retain(|(recorded_at, _, _)| {
            now.saturating_duration_since(*recorded_at) < METRICS_RETAIN
        });
        log.entries.push_back((now, run_id, metrics));
        while log.entries.len() > MAX_RETAINED_METRICS {
            log.entries.pop_front();
        }
    }

    /// 读某个回合的流式指标（没有记录过 —— 还在跑 / 已淘汰 —— 返回 `None`）。
    #[must_use]
    pub fn stream_metrics(&self, run_id: RunId) -> Option<StreamMetrics> {
        self.metrics
            .lock()
            .expect("指标表锁未被毒化")
            .entries
            .iter()
            .rev()
            .find(|(_, recorded_run, _)| *recorded_run == run_id)
            .map(|(_, _, metrics)| metrics.clone())
    }
}

/// 旧名。新代码请用 [`Runs`]。
pub type RunHub = Runs;

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::TurnId;

    fn frame(run: RunId, thread: ThreadId, seq: u64) -> Frame {
        Frame::new(
            run,
            thread,
            seq,
            Notification::TurnStarted {
                turn_id: TurnId::now(),
            },
        )
    }

    #[tokio::test]
    async fn frames_reach_subscribers() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.open(thread, run);

        let subscription = hub.subscribe(run, None).expect("应能订阅");
        let mut rx = subscription.live;
        let frame = frame(run, thread, 1);
        hub.emit(run, frame.clone());

        let got = rx.recv().await.unwrap();
        assert_eq!(got, frame);
    }

    #[tokio::test]
    async fn replay_returns_frames_after_cursor() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.open(thread, run);
        for seq in 1..=3 {
            hub.emit(run, frame(run, thread, seq));
        }

        let subscription = hub.subscribe(run, Some(1)).expect("应能订阅");
        let seqs: Vec<u64> = subscription.replay.iter().map(|frame| frame.seq).collect();
        assert_eq!(seqs, vec![2, 3]);
    }

    #[test]
    fn subscribe_to_unknown_run_is_none() {
        let hub = Runs::new();
        assert!(hub.subscribe(RunId::now(), None).is_none());
    }

    #[test]
    fn emit_live_allocates_monotonic_seq() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.open(thread, run);
        hub.emit(run, frame(run, thread, 1));

        let live = hub
            .emit_live(
                run,
                Notification::TurnStarted {
                    turn_id: TurnId::now(),
                },
            )
            .expect("通道在，应分配序号");
        assert_eq!(live.seq, 2);
        hub.emit(run, frame(run, thread, 2));
        let replay = hub.subscribe(run, Some(2)).unwrap().replay;
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].seq, 3);
    }

    /// issue #196 / PR #213 review：心跳是瞬时帧——不进回放缓冲，也不推进 seq。
    ///
    /// 连续 N 个心跳之后 `subscribe(after=0)` 仍应回放**全部真实帧**。
    #[test]
    fn transient_heartbeats_are_not_replayed_and_do_not_advance_seq() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.open(thread, run);
        for seq in 1..=3 {
            hub.emit(run, frame(run, thread, seq));
        }

        for _ in 0..16 {
            let heartbeat = hub
                .emit_transient(run, heartbeat_notification())
                .expect("通道在");
            assert_eq!(heartbeat.seq, 3, "心跳复用最后一条真实帧的 seq，不推进");
        }
        // 心跳之后真实帧继续从 4 开始。
        let next = hub
            .emit_live(
                run,
                Notification::TurnStarted {
                    turn_id: TurnId::now(),
                },
            )
            .expect("通道在");
        assert_eq!(next.seq, 4, "心跳不占用序号");

        let replay = hub.subscribe(run, Some(0)).expect("应能订阅").replay;
        let seqs: Vec<u64> = replay.iter().map(|frame| frame.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4], "全部真实帧仍在回放里");
        assert!(
            !replay
                .iter()
                .any(|frame| matches!(frame.notification, Notification::Heartbeat { .. })),
            "心跳不进回放缓冲"
        );
    }

    /// 心跳不消耗保留额度：`MAX_RETAINED_FRAMES` 满时，只有真实帧会触发淘汰。
    #[test]
    fn transient_heartbeats_do_not_consume_retention() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.open(thread, run);
        for _ in 0..MAX_RETAINED_FRAMES {
            hub.emit_live(
                run,
                Notification::TurnStarted {
                    turn_id: TurnId::now(),
                },
            )
            .expect("通道在");
        }
        let retained = u64::try_from(MAX_RETAINED_FRAMES).expect("usize 放得进 u64");

        for _ in 0..1_000 {
            hub.emit_transient(run, heartbeat_notification());
        }
        let replay = hub.subscribe(run, Some(0)).expect("应能订阅").replay;
        assert_eq!(replay.len(), MAX_RETAINED_FRAMES, "心跳不挤占保留区");
        assert_eq!(replay[0].seq, 1, "最早的真实帧仍在");
        assert_eq!(replay.last().expect("非空").seq, retained);

        // 再发一条真实帧：只淘汰最旧的一条真实帧，容量不变。
        hub.emit_live(
            run,
            Notification::TurnStarted {
                turn_id: TurnId::now(),
            },
        )
        .expect("通道在");
        let replay = hub.subscribe(run, Some(0)).expect("应能订阅").replay;
        assert_eq!(replay.len(), MAX_RETAINED_FRAMES);
        assert_eq!(replay[0].seq, 2);
        assert_eq!(replay.last().expect("非空").seq, retained + 1);
    }

    fn heartbeat_notification() -> Notification {
        Notification::Heartbeat {
            turn_id: TurnId::now(),
            ts: 0,
        }
    }

    #[test]
    fn latest_for_thread_picks_the_newest_open_run() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let first = RunId::now();
        hub.open(thread, first);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = RunId::now();
        hub.open(thread, second);
        assert_eq!(hub.latest_for_thread(thread), Some(second));
    }

    #[test]
    fn remove_drops_the_channel() {
        let hub = Runs::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.open(thread, run);
        hub.remove(run);
        assert!(hub.subscribe(run, None).is_none());
        assert!(hub.is_empty());
    }

    /// 抽象的意义：换实现不动调用方。
    #[derive(Default)]
    struct RecordingBus {
        published: Mutex<Vec<(RunId, u64)>>,
    }

    impl FrameBus for RecordingBus {
        fn open(&self, _thread_id: ThreadId, _run_id: RunId) {}
        fn emit(&self, run_id: RunId, frame: Frame) {
            self.published
                .lock()
                .expect("锁未被毒化")
                .push((run_id, frame.seq));
        }
        fn emit_live(&self, _run_id: RunId, _notification: Notification) -> Option<Frame> {
            None
        }
        fn subscribe(&self, _run_id: RunId, _after: Option<u64>) -> Option<FrameSubscription> {
            None
        }
        fn latest_for_thread(&self, _thread_id: ThreadId) -> Option<RunId> {
            None
        }
        fn retire_later(&self, _run_id: RunId) {}
        fn remove(&self, _run_id: RunId) {}
        fn len(&self) -> usize {
            0
        }
    }

    #[test]
    fn runs_accepts_any_bus_implementation() {
        let bus = Arc::new(RecordingBus::default());
        let hub = Runs::with_bus(bus.clone());
        let run = RunId::now();
        hub.emit(run, frame(run, ThreadId::now(), 7));
        assert_eq!(
            bus.published.lock().expect("锁未被毒化").as_slice(),
            &[(run, 7)]
        );
    }

    /// 指标暂存：按 run 读回，未记录的 run 返回 `None`（不伪造空指标）。
    #[test]
    fn stream_metrics_are_only_visible_for_recorded_runs() {
        let hub = Runs::new();
        let run = RunId::now();
        assert!(hub.stream_metrics(run).is_none());

        let metrics = StreamMetrics::from_samples(crate::stream_metrics::TurnSamples {
            first_frame_ms: Some(2),
            delta_offsets_ms: vec![10, 30],
            chars: 6,
            total_ms: 40,
            ..crate::stream_metrics::TurnSamples::default()
        });
        hub.record_stream_metrics(run, metrics.clone());
        assert_eq!(hub.stream_metrics(run), Some(metrics));
        assert!(hub.stream_metrics(RunId::now()).is_none());
    }
}

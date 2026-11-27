//! Redis Streams 实现的帧总线：多 worker 的 SSE 扇出与断线回放。
//!
//! 设计见 `docs/design/frame-bus.md`；契约见 `roostbot_frame` 的六条。启动期由
//! `Runs::from_settings`（`ROOSTBOT_FRAMES=redis` + `ROOSTBOT_FRAMES_URL=redis://…`）
//! 调用 [`connect`]；连不上返回 [`FramesError::Unavailable`]，**不做**事后降级。
//!
//! # 键布局
//!
//! ```text
//! rb:run:{run_id}              Stream  帧：字段 seq（十进制）与 frame（Frame JSON）
//! rb:run:{run_id}:thread       String  run → thread（存在性标记；清理 latest 时比对）
//! rb:thread:{thread_id}:latest String  该线程最近的 run id
//! ```
//!
//! **seq 用 stream 自身的 ID 表达，不另设 `:seq` 计数器**：
//! `XADD rb:run:{id} {seq}-0 seq {seq} frame {json}`。Redis 只要求 stream ID 递增，
//! 毫秒段存 seq 完全合法，于是 `XRANGE (after +` 能直接翻译成闭区间
//! `XRANGE {after+1}-0 +`，回放游标和帧序号是同一个值。引擎帧的 seq 由
//! `WireMapper` 从 1 起分配；`emit_live` 在进程内接着同一个计数器 +1（见
//! [`FrameBus::emit_live`] 的说明），所以不需要第二条 INCR 序列——也就没有
//! "INCR 的值和引擎帧 seq 漂移" 的可能。
//!
//! # 回放 + 实时不漏帧
//!
//! `subscribe(after)` 的顺序是：
//!
//! 1. 一条同步连接做 `EXISTS + XREVRANGE … COUNT 1`，拿到"当前最后一条 ID"（快照）；
//! 2. 把订阅者注册进这个 run 的 poller（poller 从快照 ID 开始 `XREAD BLOCK`）；
//! 3. 再做 `XRANGE` 取回放。
//!
//! 快照 ID 之前的帧一定在回放里；之后的帧一定被 poller 读到（XREAD 从快照 ID 续）。
//! 注册与回放之间发出的帧会同时出现在两段——契约允许**至少一次**投递，订阅方按
//! `seq` 去重。没有"先订阅 live 再取回放"的两步窗口，因此不会漏帧。
//! 网络重连时 poller 从最后的 cursor 续读，同样只会重复、不会跳过。
//!
//! # 保留期与生命周期
//!
//! - `open`：登记 `:thread` 与 `:latest`，TTL = 6 小时（对齐内存实现的 STALE 清理）。
//! - `emit`：`XADD` + `EXPIRE`；`EXPIRE` 每 30 秒最多刷一次（保留期 5 分钟，足够），
//!   避免每帧 3 条额外命令。
//! - `retire_later`：把流、标记、latest 的 TTL 改成保留期（默认 300 秒，和内存实现对齐）。
//! - `remove`：先删本地状态并立墓碑（订阅立刻 `None`），同步删 Redis 键，再排一个
//!   `Delete` 兜底（清掉可能正在写入的最后一条帧）。
//!
//! # 同步签名的代价
//!
//! `FrameBus` 的方法都是同步的。`open` / `subscribe` / `latest_for_thread` / `remove`
//! 需要立刻拿到 Redis 结果，所以用一条独立的阻塞连接做一次/两次往返，会让调用它的
//! tokio worker 线程阻塞一个 RTT（本机约 0.1 ms）。`emit` 是热路径，只把编码好的帧
//! 交给后台写任务，不阻塞引擎；`subscribe` 之后每个 **run** 一个 `XREAD BLOCK`
//! poller，订阅者各自持有自己的 `broadcast` 通道（过滤 `seq > after` 在 fan-out 里做）。
//! 将来契约若改成 `async fn`，这里应整体换成异步连接。
//!
//! # 语义边界
//!
//! - `len()` 是**本进程**的在飞 run 数（`open` 过、尚未 `remove`/过期清理），不跨 worker。
//! - 运行期 Redis 命令失败只记日志：帧可能延迟或被丢弃（传输层不是真相，ADR 0003），
//!   但不会打断回合。写队列无界；Redis 长时间不可用时内存会增长，需要监控。

mod poller;
mod wire;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use redis::Commands as _;
use redis::aio::ConnectionManager;
use redis::streams::StreamRangeReply;
use roostbot_core::{RunId, ThreadId};
use roostbot_frame::{FrameBus, FrameSubscription, FramesError};
use roostbot_protocol::{Frame, Notification};
use tokio::sync::{broadcast, mpsc};

/// 回合结束后的默认保留期，和内存实现对齐（5 分钟）。
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(300);

/// 活跃 run 的键 TTL：对齐内存实现的 6 小时兜底清理。
const ACTIVE_TTL_SECS: u64 = 6 * 3600;
/// 多频繁刷新一次元数据键（`:thread` / `:latest`）的 TTL。远小于保留期即可。
const TOUCH_EVERY: Duration = Duration::from_secs(30);
/// 超过这个时间仍未结束/未 remove 的本地 run 状态视为泄漏。
const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);
/// 每个订阅的实时通道容量。慢订阅者收到 `Lagged`——与内存实现一致。
const LIVE_CAPACITY: usize = 256;
/// 同步连接的超时：Redis 不可达时不要把 tokio worker 卡太久。
const SYNC_TIMEOUT: Duration = Duration::from_secs(2);

/// 删除 run：流、标记，以及"仅当 latest 仍指向这个 run"时的 latest。
const REMOVE_SCRIPT: &str = r"
redis.call('DEL', KEYS[1])
redis.call('DEL', KEYS[2])
if redis.call('GET', KEYS[3]) == ARGV[1] then
    return redis.call('DEL', KEYS[3])
end
return 0
";

/// 只把仍指向这个 run 的 latest 改成保留期 TTL。
const EXPIRE_LATEST_SCRIPT: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
    return redis.call('EXPIRE', KEYS[1], ARGV[2])
end
return 0
";

/// 连接 Redis 并返回总线。启动期调用：连不上就快速失败。
///
/// # Errors
/// URL 非法、认证失败、Redis 不可达：返回 [`FramesError::Unavailable`]。
pub async fn connect(url: &str) -> Result<Arc<dyn FrameBus>, FramesError> {
    connect_with_retention(url, DEFAULT_RETENTION).await
}

/// 与 [`connect`] 相同，但可指定回合结束后的保留期。
///
/// 生产用默认值；测试用它把保留期调小，验证"保留期后 `subscribe` 返回 `None`"。
///
/// # Errors
/// 同 [`connect`]。
pub async fn connect_with_retention(
    url: &str,
    retention: Duration,
) -> Result<Arc<dyn FrameBus>, FramesError> {
    let client = redis::Client::open(url).map_err(unavailable)?;
    let config = redis::AsyncConnectionConfig::new()
        .set_connection_timeout(Some(SYNC_TIMEOUT))
        .set_response_timeout(Some(SYNC_TIMEOUT));
    let mut probe = client
        .get_multiplexed_async_connection_with_config(&config)
        .await
        .map_err(unavailable)?;
    let pong: String = redis::cmd("PING")
        .query_async(&mut probe)
        .await
        .map_err(unavailable)?;
    if pong != "PONG" {
        return Err(FramesError::Unavailable(format!(
            "Redis PING 返回 {pong:?}（期望 PONG）"
        )));
    }
    // 订阅/回放走同步连接：启动期也探测一次，避免第一帧才发现同步通道不可用。
    let mut sync = new_sync_connection(&client).map_err(unavailable)?;
    let sync_pong: String = redis::cmd("PING").query(&mut sync).map_err(unavailable)?;
    if sync_pong != "PONG" {
        return Err(FramesError::Unavailable(format!(
            "Redis 同步连接 PING 返回 {sync_pong:?}（期望 PONG）"
        )));
    }
    let writer = client.get_connection_manager().await.map_err(unavailable)?;
    let (writer_tx, writer_rx) = mpsc::unbounded_channel();
    let tombstones = Arc::new(Mutex::new(HashSet::new()));
    tokio::spawn(writer_loop(writer, writer_rx, Arc::clone(&tombstones)));
    let pollers: poller::Pollers = Arc::new(Mutex::new(HashMap::new()));
    let retention = retention.max(Duration::from_secs(1));
    tracing::info!(
        retention_secs = retention.as_secs(),
        "Redis 帧总线已连接（run 结束后回放保留 {} 秒）",
        retention.as_secs()
    );
    Ok(Arc::new(RedisFrameBus {
        client,
        sync: Mutex::new(sync),
        writer: writer_tx,
        runs: Mutex::new(HashMap::new()),
        tombstones,
        pollers,
        retention,
    }))
}

fn unavailable(error: impl std::fmt::Display) -> FramesError {
    FramesError::Unavailable(format!(
        "检查 ROOSTBOT_FRAMES_URL 与 Redis 是否可达：{error}"
    ))
}

/// 每个 run 在本进程里的状态。`seq` 只在持 [`RedisFrameBus::runs`] 锁时读写。
struct RunState {
    thread_id: ThreadId,
    /// 已发出的最大序号（引擎帧 + `emit_live` 共用）。
    seq: u64,
    last_touch: Instant,
    created_at: Instant,
    retired_at: Option<Instant>,
}

/// 后台写任务的操作。所有 run 共用一个 FIFO 队列，保证同一 run 的 XADD 按 seq 顺序。
enum WriteOp {
    Frame {
        run_id: RunId,
        stream: String,
        marker: String,
        latest: String,
        seq: u64,
        json: String,
        refresh_meta: bool,
    },
    Retire {
        stream: String,
        marker: String,
        latest: String,
        run_id: RunId,
        ttl: u64,
    },
    Remove {
        run_id: RunId,
        stream: String,
        marker: String,
        latest: String,
    },
}

/// Redis Streams 帧总线。
struct RedisFrameBus {
    client: redis::Client,
    /// 同步方法（open / subscribe / latest / remove）共用的一条阻塞连接。
    sync: Mutex<redis::Connection>,
    /// 唯一的热路径队列：`emit` 只做一次无界 channel send。
    writer: mpsc::UnboundedSender<WriteOp>,
    /// 本进程 open 过的 run。
    runs: Mutex<HashMap<RunId, RunState>>,
    /// `remove` 后到后台 Delete 完成之间的墓碑：订阅立刻返回 `None`，排队的帧写入跳过。
    tombstones: Arc<Mutex<HashSet<RunId>>>,
    /// 本进程每个有订阅者的 run 一个实时 poller。
    pollers: poller::Pollers,
    retention: Duration,
}

impl RedisFrameBus {
    fn retention_secs(&self) -> u64 {
        self.retention.as_secs().max(1)
    }

    fn tombstoned(&self, run_id: RunId) -> bool {
        lock(&self.tombstones).contains(&run_id)
    }

    /// 在同步连接上执行一条命令；连接坏了就重连一次再试。
    ///
    /// 都是幂等命令（SET / GET / EXISTS / XRANGE / XREVRANGE / EXPIRE / DEL / EVAL），
    /// 重复执行安全。
    fn with_sync<T>(
        &self,
        mut command: impl FnMut(&mut redis::Connection) -> redis::RedisResult<T>,
    ) -> redis::RedisResult<T> {
        let mut connection = lock(&self.sync);
        match command(&mut connection) {
            Ok(value) => Ok(value),
            Err(first) => {
                tracing::warn!(%first, "Redis 同步命令失败，重连后重试一次");
                let mut fresh = new_sync_connection(&self.client)?;
                let value = command(&mut fresh)?;
                *connection = fresh;
                Ok(value)
            }
        }
    }
}

impl FrameBus for RedisFrameBus {
    fn open(&self, thread_id: ThreadId, run_id: RunId) {
        let marker = wire::marker_key(run_id);
        let latest = wire::latest_key(thread_id);
        let registered = self.with_sync(|connection| {
            let mut pipe = redis::pipe();
            pipe.cmd("SET")
                .arg(&marker)
                .arg(thread_id.to_string())
                .arg("EX")
                .arg(ACTIVE_TTL_SECS)
                .ignore();
            pipe.cmd("SET")
                .arg(&latest)
                .arg(run_id.to_string())
                .arg("EX")
                .arg(ACTIVE_TTL_SECS)
                .ignore();
            pipe.exec(connection)
        });
        if let Err(error) = registered {
            // open 不能失败（回合必须起跑）；帧写入会再次尝试，latest 缺失由 SSE 回落。
            tracing::warn!(%run_id, %error, "登记 run/thread 到 Redis 失败，继续起跑");
        }

        let now = Instant::now();
        let mut runs = lock(&self.runs);
        prune(&mut runs, self.retention, now);
        lock(&self.tombstones).remove(&run_id);
        runs.insert(
            run_id,
            RunState {
                thread_id,
                seq: 0,
                last_touch: now,
                created_at: now,
                retired_at: None,
            },
        );
    }

    fn emit(&self, run_id: RunId, frame: Frame) {
        if frame.run_id != run_id {
            tracing::warn!(
                %run_id,
                frame_run = %frame.run_id,
                "帧的 run_id 与参数不一致，忽略"
            );
            return;
        }
        if frame.seq == 0 {
            tracing::warn!(%run_id, "帧序号为 0（序号必须从 1 起），忽略");
            return;
        }
        let json = match wire::encode_frame(&frame) {
            Ok(json) => json,
            Err(error) => {
                tracing::warn!(%run_id, %error, "帧序列化失败，丢弃");
                return;
            }
        };

        let now = Instant::now();
        let mut runs = lock(&self.runs);
        let Some(state) = runs.get_mut(&run_id) else {
            // 与内存实现一致：emit 到没 open 的 run 是 no-op，不是错误（无人订阅也必须成功）。
            tracing::debug!(%run_id, "emit 到未 open 的 run，忽略");
            return;
        };
        state.seq = state.seq.max(frame.seq);
        let refresh_meta = now.saturating_duration_since(state.last_touch) >= TOUCH_EVERY;
        if refresh_meta {
            state.last_touch = now;
        }
        let op = WriteOp::Frame {
            run_id,
            stream: wire::stream_key(run_id),
            marker: wire::marker_key(run_id),
            latest: wire::latest_key(state.thread_id),
            seq: frame.seq,
            json,
            refresh_meta,
        };
        // 持锁发送：remove 的 Delete 必然排在这之前已发出的帧之后。
        if self.writer.send(op).is_err() {
            tracing::warn!(%run_id, "帧写入任务已退出，帧没有写进 Redis");
        }
    }

    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        let now = Instant::now();
        let mut runs = lock(&self.runs);
        let state = runs.get_mut(&run_id)?;
        // 与引擎帧共用 state.seq：引擎帧由 WireMapper 从 1 起递增，
        // 子代理完成通知必须接在它后面（契约 6）。
        let seq = state.seq.saturating_add(1);
        state.seq = seq;
        let frame = Frame::new(run_id, state.thread_id, seq, notification);
        let json = match wire::encode_frame(&frame) {
            Ok(json) => json,
            Err(error) => {
                tracing::warn!(%run_id, %error, "emit_live 帧序列化失败");
                return None;
            }
        };
        let refresh_meta = now.saturating_duration_since(state.last_touch) >= TOUCH_EVERY;
        if refresh_meta {
            state.last_touch = now;
        }
        let op = WriteOp::Frame {
            run_id,
            stream: wire::stream_key(run_id),
            marker: wire::marker_key(run_id),
            latest: wire::latest_key(state.thread_id),
            seq,
            json,
            refresh_meta,
        };
        if self.writer.send(op).is_err() {
            tracing::warn!(%run_id, "帧写入任务已退出，emit_live 的帧没有写进 Redis");
        }
        Some(frame)
    }

    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription> {
        if self.tombstoned(run_id) {
            return None;
        }
        let stream = wire::stream_key(run_id);
        let marker = wire::marker_key(run_id);

        // 1) 快照：流/标记是否存在（区分"已过期"和"还没发帧"）+ 当前最后一条 ID。
        //    最后一条 ID 是回放与实时 poller 的分界点。
        let snapshot = self.with_sync(|connection| {
            let mut pipe = redis::pipe();
            pipe.cmd("EXISTS").arg(&stream);
            pipe.cmd("EXISTS").arg(&marker);
            pipe.cmd("XREVRANGE")
                .arg(&stream)
                .arg("+")
                .arg("-")
                .arg("COUNT")
                .arg(1);
            pipe.query::<(bool, bool, StreamRangeReply)>(connection)
        });
        let (stream_exists, marker_exists, newest) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%run_id, %error, "读 run 快照失败，订阅返回 None（调用方回落 GET /threads）");
                return None;
            }
        };
        if !stream_exists && !marker_exists {
            return None;
        }
        // 已有条目的 run：poller 从最后一条之后读；还没有帧：从 after（或 0）开始等。
        let poller_cursor = newest
            .ids
            .first()
            .map_or_else(|| wire::live_start(after), |entry| entry.id.clone());

        // 2) **先挂订阅者**（拿实时），再做回放。反过来会在两步之间漏帧。
        let (sender, live) = broadcast::channel(LIVE_CAPACITY);
        {
            let mut pollers = lock(&self.pollers);
            if let Some(existing) = pollers.get(&run_id) {
                lock(&existing.subscribers).push(poller::Subscriber {
                    after: after.unwrap_or(0),
                    sender,
                });
            } else {
                let run_poller = Arc::new(poller::RunPoller::new(stream.clone(), marker.clone()));
                lock(&run_poller.subscribers).push(poller::Subscriber {
                    after: after.unwrap_or(0),
                    sender,
                });
                // spawn 成功前不要放进 registry：否则后来的订阅会挂到一个没有任务的 poller 上。
                if !poller::spawn(
                    self.client.clone(),
                    Arc::clone(&self.pollers),
                    run_id,
                    Arc::clone(&run_poller),
                    poller_cursor,
                ) {
                    return None;
                }
                pollers.insert(run_id, run_poller);
            }
        }

        // 3) 回放：seq > after。注册之前发出的帧可能在 poller 读到之前就错过了，
        //    但它们一定 ≤ XRANGE 的终点，所以会从这条回放里补齐。
        let range_start = wire::replay_start(after);
        // 单条命令不用 pipeline（pipeline 的返回值是"每条命令的回复组成的数组"）。
        let range: redis::RedisResult<StreamRangeReply> =
            self.with_sync(|connection| connection.xrange(&stream, &range_start, "+"));
        let replay: Vec<Frame> = match range {
            Ok(range) => range
                .ids
                .iter()
                .filter_map(wire::decode_frame)
                .filter(|frame| after.is_none_or(|seq| frame.seq > seq))
                .collect(),
            Err(error) => {
                tracing::warn!(%run_id, %error, "读回复放失败，订阅返回 None（调用方回落 GET /threads）");
                return None;
            }
        };

        // 回放期间可能刚被 remove：再查一次本地墓碑，别把已删的 run 当活的。
        if self.tombstoned(run_id) {
            return None;
        }
        Some(FrameSubscription { replay, live })
    }

    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId> {
        let key = wire::latest_key(thread_id);
        let raw: Option<String> = match self.with_sync(|connection| connection.get(&key)) {
            Ok(raw) => raw,
            Err(error) => {
                tracing::warn!(%thread_id, %error, "读取 thread 的 latest run 失败");
                return None;
            }
        };
        let raw = raw?;
        let Ok(run_id) = raw.parse::<RunId>() else {
            tracing::warn!(%thread_id, %raw, "latest 的值不是合法 run id");
            return None;
        };
        if self.tombstoned(run_id) {
            return None;
        }
        Some(run_id)
    }

    fn retire_later(&self, run_id: RunId) {
        let ttl = self.retention_secs();
        let mut runs = lock(&self.runs);
        let Some(state) = runs.get_mut(&run_id) else {
            return;
        };
        let _ = state.retired_at.get_or_insert(Instant::now());
        let op = WriteOp::Retire {
            stream: wire::stream_key(run_id),
            marker: wire::marker_key(run_id),
            latest: wire::latest_key(state.thread_id),
            run_id,
            ttl,
        };
        if self.writer.send(op).is_err() {
            tracing::warn!(%run_id, "帧写入任务已退出，retire_later 的 EXPIRE 没有执行");
        }
    }

    fn remove(&self, run_id: RunId) {
        let state = lock(&self.runs).remove(&run_id);
        let Some(state) = state else {
            return;
        };
        // 先立墓碑：订阅立刻 None，排队的帧写入会跳过；同步删除后就只剩"正在写"的那一帧，
        // 由后面的 Delete 兜底。
        lock(&self.tombstones).insert(run_id);
        // 立刻关闭这个 run 的所有 live 通道；poller 在下一轮看到 stop 后退出。
        if let Some(run_poller) = lock(&self.pollers).remove(&run_id) {
            run_poller.stop.store(true, Ordering::Relaxed);
            lock(&run_poller.subscribers).clear();
        }
        let stream = wire::stream_key(run_id);
        let marker = wire::marker_key(run_id);
        let latest = wire::latest_key(state.thread_id);
        let deleted = self.with_sync(|connection| {
            let script = redis::Script::new(REMOVE_SCRIPT);
            let mut invocation = script.key(&stream);
            invocation.key(&marker).key(&latest).arg(run_id.to_string());
            let _: i64 = invocation.invoke(connection)?;
            Ok(())
        });
        if let Err(error) = deleted {
            tracing::warn!(%run_id, %error, "立即删除 run 的键失败，交给后台 Delete 再试");
        }
        if self
            .writer
            .send(WriteOp::Remove {
                run_id,
                stream,
                marker,
                latest,
            })
            .is_err()
        {
            tracing::warn!(%run_id, "帧写入任务已退出，删除可能留下残留键");
        }
    }

    fn len(&self) -> usize {
        let now = Instant::now();
        let mut runs = lock(&self.runs);
        prune(&mut runs, self.retention, now);
        runs.len()
    }
}

/// 清掉本地已过保留期/太久没结束的 run 状态。
fn prune(runs: &mut HashMap<RunId, RunState>, retention: Duration, now: Instant) {
    runs.retain(|_, state| {
        let deadline = state
            .retired_at
            .map_or(state.created_at + STALE_AFTER, |retired| {
                retired + retention
            });
        now < deadline
    });
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn new_sync_connection(client: &redis::Client) -> redis::RedisResult<redis::Connection> {
    let connection = client.get_connection()?;
    connection.set_read_timeout(Some(SYNC_TIMEOUT))?;
    connection.set_write_timeout(Some(SYNC_TIMEOUT))?;
    Ok(connection)
}

/// 后台写任务：所有 run 共用一个 FIFO，保证同一 run 的 XADD 顺序。
async fn writer_loop(
    mut connection: ConnectionManager,
    mut receiver: mpsc::UnboundedReceiver<WriteOp>,
    tombstones: Arc<Mutex<HashSet<RunId>>>,
) {
    while let Some(op) = receiver.recv().await {
        match op {
            WriteOp::Frame {
                run_id,
                stream,
                marker,
                latest,
                seq,
                json,
                refresh_meta,
            } => {
                if lock(&tombstones).contains(&run_id) {
                    continue;
                }
                let written = write_frame(
                    &mut connection,
                    &stream,
                    &marker,
                    &latest,
                    seq,
                    &json,
                    refresh_meta,
                )
                .await;
                if let Err(error) = written {
                    // 不重试：XADD 可能已经落库（响应丢失），重试会因 ID 不递增而失败。
                    tracing::warn!(%run_id, %error, "帧写入 Redis 失败（本帧可能缺失）");
                }
            }
            WriteOp::Retire {
                stream,
                marker,
                latest,
                run_id,
                ttl,
            } => {
                if let Err(error) =
                    expire_run(&mut connection, &stream, &marker, &latest, run_id, ttl).await
                {
                    tracing::warn!(%run_id, %error, "设置保留期失败（键仍按 6 小时 TTL 过期）");
                }
            }
            WriteOp::Remove {
                run_id,
                stream,
                marker,
                latest,
            } => match delete_run(&mut connection, &stream, &marker, &latest, run_id).await {
                Ok(()) => {
                    lock(&tombstones).remove(&run_id);
                }
                Err(error) => {
                    // 保留墓碑：宁可这个进程看不到，也别让残留/重建的流被当成活 run。
                    tracing::warn!(%run_id, %error, "后台删除 run 失败，保留本地墓碑");
                }
            },
        }
    }
}

async fn write_frame(
    connection: &mut ConnectionManager,
    stream: &str,
    marker: &str,
    latest: &str,
    seq: u64,
    json: &str,
    refresh_meta: bool,
) -> redis::RedisResult<()> {
    let mut pipe = redis::pipe();
    pipe.cmd("XADD")
        .arg(stream)
        .arg(wire::stream_id(seq))
        .arg("seq")
        .arg(seq)
        .arg("frame")
        .arg(json)
        .ignore();
    pipe.cmd("EXPIRE").arg(stream).arg(ACTIVE_TTL_SECS).ignore();
    if refresh_meta {
        pipe.cmd("EXPIRE").arg(marker).arg(ACTIVE_TTL_SECS).ignore();
        pipe.cmd("EXPIRE").arg(latest).arg(ACTIVE_TTL_SECS).ignore();
    }
    pipe.exec_async(&mut *connection).await
}

async fn expire_run(
    connection: &mut ConnectionManager,
    stream: &str,
    marker: &str,
    latest: &str,
    run_id: RunId,
    ttl: u64,
) -> redis::RedisResult<()> {
    let mut pipe = redis::pipe();
    pipe.cmd("EXPIRE").arg(stream).arg(ttl).ignore();
    pipe.cmd("EXPIRE").arg(marker).arg(ttl).ignore();
    pipe.exec_async(&mut *connection).await?;

    let script = redis::Script::new(EXPIRE_LATEST_SCRIPT);
    let mut invocation = script.key(latest);
    invocation.arg(run_id.to_string()).arg(ttl);
    let _: i64 = invocation.invoke_async(&mut *connection).await?;
    Ok(())
}

async fn delete_run(
    connection: &mut ConnectionManager,
    stream: &str,
    marker: &str,
    latest: &str,
    run_id: RunId,
) -> redis::RedisResult<()> {
    let script = redis::Script::new(REMOVE_SCRIPT);
    let mut invocation = script.key(stream);
    invocation.key(marker).key(latest).arg(run_id.to_string());
    let _: i64 = invocation.invoke_async(&mut *connection).await?;
    Ok(())
}

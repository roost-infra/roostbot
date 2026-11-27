//! NATS 工作线程：把同步 [`FrameBus`](roostbot_frame::FrameBus) 的模式一一映射到
//! JetStream（stream / KV / ephemeral pull consumer）。
//!
//! 所有命令在**一条** async 循环里串行处理：这既让"先 emit 后 subscribe"可回放，
//! 也让 stream sequence 的预测（上一次 ack + 1）成立。命令本身来自 [`crate::bus`]，
//! 每个需要返回值的命令带一个 `std::sync::mpsc::SyncSender` 回传结果。

use std::collections::HashMap;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::jetstream::consumer::pull::Stream as MessageStream;
use async_nats::jetstream::consumer::{self, AckPolicy, DeliverPolicy, PullConsumer};
use async_nats::jetstream::stream::{self, DiscardPolicy, StorageType, Stream};
use async_nats::jetstream::{self, Context, Message, kv};
use futures_util::StreamExt;
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Frame, Notification};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};

use crate::NatsFramesConfig;

/// `threads` KV 桶：`{thread_id} → {run_id, at}`。
const KV_BUCKET: &str = "threads";
/// 回放 fetch 的等待上限。正常情况下要多少给多少；只有"要的比实际多"（消息已过期）时会等满。
const REPLAY_FETCH_EXPIRES: Duration = Duration::from_millis(200);
/// 实时消息流连续出错多少次后放弃（SSE 侧会断开，客户端重连或回落 `GET /threads`）。
const MAX_STREAM_ERRORS: u32 = 5;
/// 未 ack 消息的重投间隔：订阅端 ack 很快，这个值只影响进程崩溃后的重投延迟。
const CONSUMER_ACK_WAIT: Duration = Duration::from_secs(30);
/// ephemeral consumer 在持续拉取期间存活；空闲 30s 后由服务端回收。
const CONSUMER_INACTIVE_THRESHOLD: Duration = Duration::from_secs(30);

/// 同步调用方等待结果用的回传通道。
pub(crate) type Reply<T> = SyncSender<T>;

/// 从 [`crate::bus`] 投递到工作线程的一次操作。
pub(crate) enum Command {
    /// 登记 run：创建 stream + 写 KV 线程指针。
    Open {
        thread_id: ThreadId,
        run_id: RunId,
        reply: Reply<Result<(), String>>,
    },
    /// 引擎帧：热路径只入队，不阻塞调用方。
    Emit { run_id: RunId, frame: Frame },
    /// 总线分配序号的实时帧（子代理完成通知等）。
    EmitLive {
        run_id: RunId,
        thread_id: ThreadId,
        notification: Notification,
        reply: Reply<Option<Frame>>,
    },
    /// 回放 + 实时订阅。
    Subscribe {
        run_id: RunId,
        after: Option<u64>,
        reply: Reply<Option<Subscribed>>,
    },
    /// 线程最近一次 run（KV 读）。
    LatestForThread {
        thread_id: ThreadId,
        reply: Reply<Option<RunId>>,
    },
    /// 回合结束后保留一段时间再删流。
    Retire { run_id: RunId },
    /// 立即删流。
    Remove { run_id: RunId },
    /// 保留期到点后清掉本地缓存（由 [`Command::Retire`] 的定时任务投回）。
    Purge { run_id: RunId },
}

/// 一次订阅的同步结果：回放帧 + 之后的实时广播。
pub(crate) struct Subscribed {
    pub(crate) replay: Vec<Frame>,
    pub(crate) live: broadcast::Receiver<Frame>,
}

/// KV `threads` 的值。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ThreadPointer {
    run_id: RunId,
    /// unix 毫秒；只用于排查，不参与排序（`open` 的先后即覆盖顺序）。
    at: u64,
}

/// 回放窗口：consumer 从哪开始拉、预期拉多少条。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayWindow {
    start: u64,
    expected: u64,
}

/// NATS 侧的状态机。整个进程（每个总线实例）只有一份，只在工作线程里被访问。
pub(crate) struct Worker {
    js: Context,
    kv: kv::Store,
    retention: Duration,
    max_frames: i64,
    channel_capacity: usize,
    /// 本地在飞 run（`len` 与 `emit_live` 的 thread 查找都靠它）。
    runs: Arc<Mutex<HashMap<RunId, ThreadId>>>,
    /// 回收缓存时把命令投回自己。
    purge: mpsc::UnboundedSender<Command>,
    /// 已建流的缓存句柄（发布按 subject，句柄只用于 info/consumer）。
    streams: HashMap<RunId, Stream>,
    /// 每个 run 上一次 ack 的 stream sequence：发布前 +1 作为预测 seq。
    last_seq: HashMap<RunId, u64>,
}

impl Worker {
    /// 连接 NATS 并建好 KV 桶（启动期；失败即 `Unavailable`）。
    pub(crate) async fn new(
        url: &str,
        config: NatsFramesConfig,
        runs: Arc<Mutex<HashMap<RunId, ThreadId>>>,
        purge: mpsc::UnboundedSender<Command>,
    ) -> Result<Self, String> {
        let options = async_nats::ConnectOptions::new()
            .connection_timeout(Duration::from_secs(2))
            .request_timeout(Some(Duration::from_secs(10)));
        let client = async_nats::connect_with_options(url, options)
            .await
            .map_err(|err| format!("连接 {url} 失败：{err}"))?;
        let js = jetstream::new(client);
        let kv = Self::open_kv(&js).await?;
        let max_frames = i64::try_from(config.max_frames).unwrap_or(i64::MAX);
        Ok(Self {
            js,
            kv,
            retention: config.retention,
            max_frames,
            channel_capacity: config.channel_capacity,
            runs,
            purge,
            streams: HashMap::new(),
            last_seq: HashMap::new(),
        })
    }

    /// 建 KV 桶。多 worker 同时启动会撞 "already in use"，退一步直接绑定已有桶。
    async fn open_kv(js: &Context) -> Result<kv::Store, String> {
        let config = kv::Config {
            bucket: KV_BUCKET.to_owned(),
            description: "roostbot 线程 → 最近 run".to_owned(),
            history: 1,
            storage: StorageType::File,
            ..Default::default()
        };
        match js.create_or_update_key_value(config).await {
            Ok(store) => Ok(store),
            Err(create_err) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                js.get_key_value(KV_BUCKET).await.map_err(|_| {
                    format!(
                        "创建 KV 桶 {KV_BUCKET} 失败（nats-server 需要开 JetStream：`-js`）：{create_err}"
                    )
                })
            }
        }
    }

    /// 串行命令循环。命令通道关闭（总线被 drop）时退出。
    pub(crate) async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = commands.recv().await {
            self.handle(command).await;
        }
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Open {
                thread_id,
                run_id,
                reply,
            } => {
                let _ = reply.send(self.open(thread_id, run_id).await);
            }
            Command::Emit { run_id, frame } => {
                if let Err(err) = self.publish(run_id, frame).await {
                    // 契约 3：发布失败不能打断回合，只记日志。
                    tracing::warn!(
                        target: "roostbot_frame_nats",
                        %run_id,
                        error = %err,
                        "帧发布失败（回合继续）"
                    );
                }
            }
            Command::EmitLive {
                run_id,
                thread_id,
                notification,
                reply,
            } => {
                let frame = Frame::new(run_id, thread_id, 0, notification);
                let result = match self.publish(run_id, frame).await {
                    Ok(frame) => Some(frame),
                    Err(err) => {
                        tracing::warn!(
                            target: "roostbot_frame_nats",
                            %run_id,
                            error = %err,
                            "emit_live 发布失败"
                        );
                        None
                    }
                };
                let _ = reply.send(result);
            }
            Command::Subscribe {
                run_id,
                after,
                reply,
            } => {
                let _ = reply.send(self.subscribe(run_id, after).await);
            }
            Command::LatestForThread { thread_id, reply } => {
                let _ = reply.send(self.latest_for_thread(thread_id).await);
            }
            Command::Retire { run_id } => self.retire(run_id),
            Command::Remove { run_id } => self.remove(run_id).await,
            Command::Purge { run_id } => {
                self.streams.remove(&run_id);
                self.last_seq.remove(&run_id);
            }
        }
    }

    /// 登记 run：流在这里就创建（不是懒到首帧），这样"刚开跑还没出帧"的 SSE 也能订阅。
    async fn open(&mut self, thread_id: ThreadId, run_id: RunId) -> Result<(), String> {
        self.runs
            .lock()
            .expect("run 表锁未被毒化")
            .insert(run_id, thread_id);
        let stream = self
            .ensure_stream(run_id)
            .await
            .ok_or_else(|| format!("创建帧流 {} 失败", stream_name(run_id)))?;
        match stream.get_info().await {
            Ok(info) => {
                self.last_seq.insert(run_id, info.state.last_sequence);
            }
            Err(err) => tracing::warn!(
                target: "roostbot_frame_nats",
                %run_id,
                error = %err,
                "读取 stream info 失败，首帧 seq 只以服务端 metadata 为准"
            ),
        }
        let pointer = ThreadPointer {
            run_id,
            at: now_millis(),
        };
        let value =
            serde_json::to_vec(&pointer).map_err(|err| format!("序列化线程指针失败：{err}"))?;
        self.kv
            .put(thread_id.to_string(), value.into())
            .await
            .map_err(|err| format!("写 KV threads.{thread_id} 失败：{err}"))?;
        Ok(())
    }

    /// 发布一帧并返回**服务端确认后**的帧（`seq` 已改成 stream sequence）。
    async fn publish(&mut self, run_id: RunId, mut frame: Frame) -> Result<Frame, String> {
        self.ensure_stream(run_id)
            .await
            .ok_or_else(|| format!("帧流 {} 不可用", stream_name(run_id)))?;
        let predicted = self
            .last_seq
            .get(&run_id)
            .map(|last| last.saturating_add(1));
        // 预测值只是让落盘 payload 自解释；订阅侧仍以 metadata 的 stream sequence 为准。
        frame.seq = predicted.unwrap_or(0);
        let payload = serde_json::to_vec(&frame).map_err(|err| format!("序列化帧失败：{err}"))?;
        let ack = self
            .js
            .publish(subject(run_id), payload.into())
            .await
            .map_err(|err| format!("发布帧到 {} 失败：{err}", subject(run_id)))?
            .await
            .map_err(|err| format!("等待发布 ack 失败：{err}"))?;
        if let Some(predicted) = predicted
            && ack.sequence != predicted
        {
            tracing::warn!(
                target: "roostbot_frame_nats",
                %run_id,
                predicted,
                actual = ack.sequence,
                "帧 seq 预测与实际 stream sequence 不一致（并发发布或流重建），以服务端为准"
            );
        }
        frame.seq = ack.sequence;
        self.last_seq.insert(run_id, ack.sequence);
        Ok(frame)
    }

    /// 回放 + 实时订阅。返回 `None` 表示该 run 的帧已不可用（未开始/已过期/已删除）。
    async fn subscribe(&mut self, run_id: RunId, after: Option<u64>) -> Option<Subscribed> {
        let stream = self.stream_handle(run_id).await?;
        let info = match stream.get_info().await {
            Ok(info) => info,
            Err(err) => {
                tracing::warn!(
                    target: "roostbot_frame_nats",
                    %run_id,
                    error = %err,
                    "读取帧流失败"
                );
                return None;
            }
        };
        let state = &info.state;
        // 契约 5：保留期后（消息全被 max_age/清理掉）返回 None，调用方回落 GET /threads。
        if state.messages == 0 && state.last_sequence > 0 {
            tracing::debug!(
                target: "roostbot_frame_nats",
                %run_id,
                last_sequence = state.last_sequence,
                "帧流已过保留期，subscribe 返回 None"
            );
            return None;
        }
        let after_seq = after.unwrap_or(0);
        let window = replay_window(after, state.last_sequence, state.messages);
        let boundary = state.last_sequence;

        let consumer: PullConsumer = match stream
            .create_consumer(consumer::pull::Config {
                durable_name: None,
                name: None,
                deliver_policy: DeliverPolicy::ByStartSequence {
                    start_sequence: window.start,
                },
                ack_policy: AckPolicy::Explicit,
                ack_wait: CONSUMER_ACK_WAIT,
                max_deliver: -1,
                inactive_threshold: CONSUMER_INACTIVE_THRESHOLD,
                ..Default::default()
            })
            .await
        {
            Ok(consumer) => consumer,
            Err(err) => {
                tracing::warn!(
                    target: "roostbot_frame_nats",
                    %run_id,
                    error = %err,
                    "创建 ephemeral pull consumer 失败"
                );
                return None;
            }
        };

        // 广播通道必须在 fetch 之前建好：fetch 期间新到的帧直接进实时侧，不会漏。
        let (sender, live) = broadcast::channel(self.channel_capacity);
        let mut replay = Vec::new();
        if window.expected > 0 {
            let max_messages = usize::try_from(window.expected).unwrap_or(usize::MAX);
            let fetched = consumer
                .fetch()
                .max_messages(max_messages)
                .expires(REPLAY_FETCH_EXPIRES)
                .messages()
                .await;
            match fetched {
                Ok(mut messages) => {
                    while let Some(item) = messages.next().await {
                        let message = match item {
                            Ok(message) => message,
                            Err(err) => {
                                tracing::debug!(
                                    target: "roostbot_frame_nats",
                                    %run_id,
                                    error = %err,
                                    "回放 fetch 结束"
                                );
                                break;
                            }
                        };
                        let frame = decode(&message);
                        // 先 ack 再分发：consumer 游标只前进一次，后面的 messages() 从下一条开始。
                        if let Err(err) = message.ack().await {
                            tracing::debug!(
                                target: "roostbot_frame_nats",
                                error = %err,
                                "回放消息 ack 失败"
                            );
                        }
                        if let Some(frame) = frame {
                            if frame.seq > after_seq && frame.seq <= boundary {
                                replay.push(frame);
                            } else {
                                let _ = sender.send(frame);
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        target: "roostbot_frame_nats",
                        %run_id,
                        error = %err,
                        "回放 fetch 失败"
                    );
                    return None;
                }
            }
        }

        let messages = match consumer.messages().await {
            Ok(messages) => messages,
            Err(err) => {
                tracing::warn!(
                    target: "roostbot_frame_nats",
                    %run_id,
                    error = %err,
                    "建立实时帧流失败"
                );
                return None;
            }
        };
        tokio::spawn(forward_live(
            consumer,
            messages,
            sender.clone(),
            run_id,
            after_seq,
        ));
        Some(Subscribed { replay, live })
    }

    async fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId> {
        match self.kv.get(thread_id.to_string()).await {
            Ok(Some(value)) => match serde_json::from_slice::<ThreadPointer>(&value) {
                Ok(pointer) => Some(pointer.run_id),
                Err(err) => {
                    tracing::warn!(
                        target: "roostbot_frame_nats",
                        %thread_id,
                        error = %err,
                        "KV 线程指针格式非法"
                    );
                    None
                }
            },
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(
                    target: "roostbot_frame_nats",
                    %thread_id,
                    error = %err,
                    "读 KV 线程指针失败"
                );
                None
            }
        }
    }

    /// 回合结束后保留 `retention`，再显式删流回收对象；`max_age` 是这之前的兜底。
    fn retire(&mut self, run_id: RunId) {
        let js = self.js.clone();
        let runs = Arc::clone(&self.runs);
        let purge = self.purge.clone();
        let retention = self.retention;
        tokio::spawn(async move {
            tokio::time::sleep(retention).await;
            if let Err(err) = js.delete_stream(stream_name(run_id)).await {
                tracing::debug!(
                    target: "roostbot_frame_nats",
                    %run_id,
                    error = %err,
                    "保留期后删除帧流失败（可能已被 remove 或服务端清理）"
                );
            }
            runs.lock().expect("run 表锁未被毒化").remove(&run_id);
            let _ = purge.send(Command::Purge { run_id });
        });
    }

    async fn remove(&mut self, run_id: RunId) {
        self.streams.remove(&run_id);
        self.last_seq.remove(&run_id);
        self.runs.lock().expect("run 表锁未被毒化").remove(&run_id);
        if let Err(err) = self.js.delete_stream(stream_name(run_id)).await {
            tracing::debug!(
                target: "roostbot_frame_nats",
                %run_id,
                error = %err,
                "立即删除帧流失败（可能已删除）"
            );
        }
    }

    /// 已有的流（不创建）：订阅未知/已过期的 run 必须返回 `None`。
    async fn stream_handle(&mut self, run_id: RunId) -> Option<Stream> {
        if let Some(stream) = self.streams.get(&run_id) {
            return Some(stream.clone());
        }
        match self.js.get_stream(stream_name(run_id)).await {
            Ok(stream) => {
                self.streams.insert(run_id, stream.clone());
                Some(stream)
            }
            Err(err) => {
                tracing::debug!(
                    target: "roostbot_frame_nats",
                    %run_id,
                    error = %err,
                    "帧流不存在（未开始或已过期）"
                );
                None
            }
        }
    }

    async fn ensure_stream(&mut self, run_id: RunId) -> Option<Stream> {
        if let Some(stream) = self.streams.get(&run_id) {
            return Some(stream.clone());
        }
        let config = self.stream_config(run_id);
        match self.js.get_or_create_stream(config).await {
            Ok(stream) => {
                self.streams.insert(run_id, stream.clone());
                Some(stream)
            }
            Err(err) => {
                // 多 worker 并发创建时可能回 "already in use"，再查一次。
                if let Ok(stream) = self.js.get_stream(stream_name(run_id)).await {
                    self.streams.insert(run_id, stream.clone());
                    Some(stream)
                } else {
                    tracing::warn!(
                        target: "roostbot_frame_nats",
                        %run_id,
                        error = %err,
                        "创建/查询帧流失败"
                    );
                    None
                }
            }
        }
    }

    fn stream_config(&self, run_id: RunId) -> stream::Config {
        stream::Config {
            name: stream_name(run_id),
            description: Some(
                "roostbot 在飞回合的帧传输层（真相在 items，见 ADR 0003）".to_owned(),
            ),
            subjects: vec![subject(run_id)],
            retention: stream::RetentionPolicy::Limits,
            max_age: self.retention,
            max_messages: self.max_frames,
            storage: StorageType::File,
            num_replicas: 1,
            discard: DiscardPolicy::Old,
            ..Default::default()
        }
    }
}

/// 实时转发：把 consumer 拉到的消息改写成帧后送进广播通道。
///
/// 同时盯 `sender.closed()`：所有 `broadcast::Receiver` 都 drop 后立刻退出，
/// 停掉拉取，ephemeral consumer 由服务端按 `inactive_threshold` 回收。
async fn forward_live(
    consumer: PullConsumer,
    mut messages: MessageStream,
    sender: broadcast::Sender<Frame>,
    run_id: RunId,
    after_seq: u64,
) {
    // 持有 consumer 句柄：只要还在拉取，ephemeral consumer 就不算空闲。
    let _consumer = consumer;
    let mut errors: u32 = 0;
    loop {
        tokio::select! {
            () = sender.closed() => break,
            item = messages.next() => match item {
                None => break,
                Some(Err(err)) => {
                    errors += 1;
                    tracing::warn!(
                        target: "roostbot_frame_nats",
                        %run_id,
                        error = %err,
                        "帧订阅消息流出错"
                    );
                    if errors >= MAX_STREAM_ERRORS {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Some(Ok(message)) => {
                    errors = 0;
                    if let Some(frame) = decode(&message)
                        && frame.seq > after_seq
                    {
                        let _ = sender.send(frame);
                    }
                    if let Err(err) = message.ack().await {
                        tracing::debug!(
                            target: "roostbot_frame_nats",
                            %run_id,
                            error = %err,
                            "实时帧 ack 失败"
                        );
                    }
                }
            }
        }
    }
}

/// 反序列化 + **用服务端 stream sequence 重写 seq**（seq 的唯一权威来源）。
fn decode(message: &Message) -> Option<Frame> {
    let info = match message.info() {
        Ok(info) => info,
        Err(err) => {
            tracing::warn!(
                target: "roostbot_frame_nats",
                error = %err,
                "帧消息缺少 JetStream metadata，丢弃"
            );
            return None;
        }
    };
    let mut frame: Frame = match serde_json::from_slice(&message.payload) {
        Ok(frame) => frame,
        Err(err) => {
            tracing::warn!(
                target: "roostbot_frame_nats",
                error = %err,
                "帧反序列化失败，丢弃"
            );
            return None;
        }
    };
    frame.seq = info.stream_sequence;
    Some(frame)
}

/// 回放窗口。
///
/// `available` 是流里当前实际存在的消息数：调用方的 `after` 可能早于流里最旧的消息
/// （部分已过期），这时只能回放剩下的，不能按 `last - after` 要，否则 fetch 会等满超时。
fn replay_window(after: Option<u64>, last: u64, available: u64) -> ReplayWindow {
    let after = after.unwrap_or(0);
    // 调用方游标可能比流还新（流被重建/重置）：先对齐到流尾，实时侧再按 seq 过滤。
    let start = after.saturating_add(1).min(last.saturating_add(1)).max(1);
    let expected = if last >= start { last - start + 1 } else { 0 }.min(available);
    ReplayWindow { start, expected }
}

fn stream_name(run_id: RunId) -> String {
    format!("RUN_{run_id}")
}

fn subject(run_id: RunId) -> String {
    format!("frames.{run_id}")
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_window_covers_entire_stream_for_fresh_subscriber() {
        assert_eq!(
            replay_window(None, 3, 3),
            ReplayWindow {
                start: 1,
                expected: 3
            }
        );
        // after=Some(0) 与 None 等价：只发 seq > 0。
        assert_eq!(replay_window(Some(0), 3, 3), replay_window(None, 3, 3));
    }

    #[test]
    fn replay_window_honours_after_cursor() {
        // 已有 1..4，after=2 → 只要 3、4。
        assert_eq!(
            replay_window(Some(2), 4, 4),
            ReplayWindow {
                start: 3,
                expected: 2
            }
        );
        // after 正好是末尾 → 纯实时。
        assert_eq!(
            replay_window(Some(2), 2, 2),
            ReplayWindow {
                start: 3,
                expected: 0
            }
        );
    }

    #[test]
    fn replay_window_clamps_to_messages_still_present() {
        // 1..3 已过期，流里只剩 4..6；after=0 只能要 3 条，不能要 6 条等满超时。
        assert_eq!(
            replay_window(None, 6, 3),
            ReplayWindow {
                start: 1,
                expected: 3
            }
        );
    }

    #[test]
    fn replay_window_tolerates_cursor_ahead_of_stream() {
        // 调用方游标比流还新：不 panic、不回放，实时侧过滤。
        assert_eq!(
            replay_window(Some(5), 2, 2),
            ReplayWindow {
                start: 3,
                expected: 0
            }
        );
        assert_eq!(
            replay_window(Some(u64::MAX), 2, 2),
            ReplayWindow {
                start: 3,
                expected: 0
            }
        );
    }

    #[test]
    fn replay_window_on_empty_stream_waits_for_live() {
        assert_eq!(
            replay_window(None, 0, 0),
            ReplayWindow {
                start: 1,
                expected: 0
            }
        );
    }

    #[test]
    fn stream_and_subject_are_per_run() {
        let run_id = RunId::now();
        assert_eq!(stream_name(run_id), format!("RUN_{run_id}"));
        assert_eq!(subject(run_id), format!("frames.{run_id}"));
    }

    #[test]
    fn thread_pointer_round_trips_through_json() {
        let pointer = ThreadPointer {
            run_id: RunId::now(),
            at: 1_700_000_000_000,
        };
        let encoded = serde_json::to_vec(&pointer).expect("序列化");
        let decoded: ThreadPointer = serde_json::from_slice(&encoded).expect("反序列化");
        assert_eq!(decoded.run_id, pointer.run_id);
        assert_eq!(decoded.at, pointer.at);
    }
}

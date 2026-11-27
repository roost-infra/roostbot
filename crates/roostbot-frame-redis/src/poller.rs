//! 每个 run 一个 `XREAD BLOCK` 后台任务，把新条目分发给该 run 的所有订阅者。
//!
//! 为什么不能只有一条共享 `broadcast::Sender`：`FrameBus::subscribe(after)` 的实时段
//! 也必须只发 `seq > after`。共享广播没法按订阅过滤（晚启动的 poller 会把历史帧
//! 当实时帧发给新订阅者）。所以每个订阅者有自己的 `broadcast::Sender`（容量
//! `LIVE_CAPACITY`），run poller 在转发时按订阅者的 `after` 过滤。
//!
//! 每条 SSE 连接一条 Redis 连接。`XREAD BLOCK` 会占住连接，不能和写路径共用
//! 多路复用连接，否则 BLOCK 期间整条管道的响应都被拖住。
//!
//! ## 不漏帧的交接
//!
//! poller 的起点是 `subscribe` 里 `XREVRANGE ... COUNT 1` 读到的"当前最后一条 ID"。
//! 订阅者先注册进 poller、再做 `XRANGE` 回放：
//! - 快照 ID 之前的帧由回放补齐；
//! - 快照 ID 之后的帧一定被 poller 读到（XREAD 从快照 ID 续）；
//! - 注册和回放之间发出的帧会同时出现在回放和实时段——契约允许**至少一次**投递，
//!   订阅方按 `seq` 去重。
//!
//! 新订阅者加入已有的 run poller 时不需要改 cursor：poller 已经读过的历史帧由新
//! 订阅者自己的 `XRANGE` 覆盖，之后的新帧由 fan-out 补齐。
//!
//! 所有订阅者都断开后 poller 退出（在 registry 锁下复查，避免和刚注册的订阅者竞态）；
//! run 的保留期到了（`:thread` 标记过期）或 `remove` 时也退出，关闭所有 live 通道。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use redis::AsyncCommands as _;
use redis::aio::MultiplexedConnection;
use redis::streams::{StreamReadOptions, StreamReadReply};
use roostbot_core::RunId;
use roostbot_protocol::Frame;
use tokio::sync::broadcast;

use crate::wire;

/// `XREAD BLOCK` 的等待时长。超时只用来检查"订阅者还在不在"和 run 是否已过期。
const READ_BLOCK_MS: usize = 1_000;
/// 单次最多取多少条，追上积压时不至于一口吃下整个流。
const READ_COUNT: usize = 256;
/// 断线后的重连间隔。
const RETRY_DELAY: Duration = Duration::from_millis(500);
/// 连接/响应超时。响应超时必须大于 `READ_BLOCK_MS`，否则 BLOCK 会被当成超时错误。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// run → poller。poller 退出时在锁下删除自己（与 `subscribe` 的注册互斥）。
pub(crate) type Pollers = Arc<Mutex<HashMap<RunId, Arc<RunPoller>>>>;

/// 一个订阅者：自己的通道 + 只收 `seq > after` 的过滤条件。
pub(crate) struct Subscriber {
    pub(crate) after: u64,
    pub(crate) sender: broadcast::Sender<Frame>,
}

/// 一个 run 的实时转发器。多个订阅共享，但各自有独立通道。
pub(crate) struct RunPoller {
    pub(crate) stream: String,
    pub(crate) marker: String,
    pub(crate) subscribers: Mutex<Vec<Subscriber>>,
    pub(crate) stop: AtomicBool,
}

impl RunPoller {
    pub(crate) fn new(stream: String, marker: String) -> Self {
        Self {
            stream,
            marker,
            subscribers: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        }
    }
}

/// 起一个 run poller。返回是否成功交给 tokio（不在运行时里时回放仍可用，实时段不可用）。
pub(crate) fn spawn(
    client: redis::Client,
    pollers: Pollers,
    run_id: RunId,
    poller: Arc<RunPoller>,
    cursor: String,
) -> bool {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::error!("subscribe 不在 tokio 运行时内：实时段不会启动（回放不受影响）");
        return false;
    };
    handle.spawn(async move {
        run(client, &pollers, run_id, &poller, cursor).await;
    });
    true
}

async fn run(
    client: redis::Client,
    pollers: &Pollers,
    run_id: RunId,
    poller: &Arc<RunPoller>,
    mut cursor: String,
) {
    let config = redis::AsyncConnectionConfig::new()
        .set_connection_timeout(Some(CONNECT_TIMEOUT))
        .set_response_timeout(Some(RESPONSE_TIMEOUT));
    loop {
        if poller.stop.load(Ordering::Relaxed) {
            shutdown(pollers, run_id, poller, true);
            return;
        }
        if prune(poller) == 0 && shutdown(pollers, run_id, poller, false) {
            return;
        }
        let mut connection = match client
            .get_multiplexed_async_connection_with_config(&config)
            .await
        {
            Ok(connection) => connection,
            Err(error) => {
                tracing::warn!(%error, "run poller 连接 Redis 失败，稍后重试");
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
        };
        match read_loop(&mut connection, poller, &mut cursor).await {
            ReadOutcome::ClosedGone => {
                shutdown(pollers, run_id, poller, true);
                return;
            }
            ReadOutcome::ClosedNoSubscribers => {
                // 在 registry 锁下复查：如果刚好有新订阅注册进来，继续跑。
                if shutdown(pollers, run_id, poller, false) {
                    return;
                }
            }
            ReadOutcome::Reconnect => tokio::time::sleep(RETRY_DELAY).await,
        }
    }
}

/// 把 poller 从 registry 摘掉并关闭所有 live 通道。
///
/// `force = false` 只用于"没有订阅者"：在 registry 锁下复查订阅者列表，若有新订阅
/// 则返回 `false` 让它继续跑。`force = true` 表示 run 已过期/被 remove，无条件收尾。
fn shutdown(pollers: &Pollers, run_id: RunId, poller: &Arc<RunPoller>, force: bool) -> bool {
    let mut registry = crate::lock(pollers);
    let is_current = registry
        .get(&run_id)
        .is_some_and(|current| Arc::ptr_eq(current, poller));
    if !is_current {
        // 已经被 remove 或替换：只关掉自己的订阅者，别碰 registry。
        crate::lock(&poller.subscribers).clear();
        return true;
    }
    {
        let mut subscribers = crate::lock(&poller.subscribers);
        if !force && !subscribers.is_empty() {
            return false;
        }
        subscribers.clear();
    }
    registry.remove(&run_id);
    true
}

/// 丢掉已经断开接收端（receiver 被 drop）的订阅者，返回剩余数量。
fn prune(poller: &RunPoller) -> usize {
    let mut subscribers = crate::lock(&poller.subscribers);
    subscribers.retain(|subscriber| subscriber.sender.receiver_count() > 0);
    subscribers.len()
}

/// 按订阅者的 `after` 过滤后分发一帧。返回剩余订阅者数量（0 = 可以收尾了）。
fn fanout(poller: &RunPoller, frame: &Frame) -> usize {
    let mut subscribers = crate::lock(&poller.subscribers);
    subscribers.retain(|subscriber| {
        if subscriber.sender.receiver_count() == 0 {
            return false;
        }
        if frame.seq <= subscriber.after {
            return true;
        }
        subscriber.sender.send(frame.clone()).is_ok()
    });
    subscribers.len()
}

enum ReadOutcome {
    /// run 的保留期到了（或 `remove`）：流自然结束。
    ClosedGone,
    /// 所有订阅者都断开了：poller 可以退出。
    ClosedNoSubscribers,
    /// 连接/命令失败：重新建连，从最后的 cursor 续读（可能重复最后一条，按 seq 去重）。
    Reconnect,
}

async fn read_loop(
    connection: &mut MultiplexedConnection,
    poller: &RunPoller,
    cursor: &mut String,
) -> ReadOutcome {
    let options = StreamReadOptions::default()
        .block(READ_BLOCK_MS)
        .count(READ_COUNT);
    loop {
        if prune(poller) == 0 {
            return ReadOutcome::ClosedNoSubscribers;
        }
        let keys = [poller.stream.as_str()];
        let ids = [cursor.as_str()];
        let read: redis::RedisResult<Option<StreamReadReply>> =
            connection.xread_options(&keys, &ids, &options).await;
        match read {
            Ok(Some(reply)) => {
                for stream_reply in reply.keys {
                    for entry in stream_reply.ids {
                        if let Some(frame) = wire::decode_frame(&entry)
                            && fanout(poller, &frame) == 0
                        {
                            return ReadOutcome::ClosedNoSubscribers;
                        }
                        *cursor = entry.id;
                    }
                }
            }
            // BLOCK 超时：检查订阅者是否还在，也检查 run 是否已过保留期。
            Ok(None) => {
                let exists = redis::cmd("EXISTS")
                    .arg(&poller.marker)
                    .query_async::<bool>(connection)
                    .await;
                match exists {
                    Ok(true) => {
                        if prune(poller) == 0 {
                            return ReadOutcome::ClosedNoSubscribers;
                        }
                    }
                    Ok(false) => return ReadOutcome::ClosedGone,
                    Err(error) => {
                        tracing::warn!(%error, "run poller 检查保留期失败，重连");
                        return ReadOutcome::Reconnect;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "XREAD BLOCK 失败，重连");
                return ReadOutcome::Reconnect;
            }
        }
    }
}

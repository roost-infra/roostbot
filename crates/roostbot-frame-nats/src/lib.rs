//! NATS JetStream 实现的帧总线（多 worker 的 SSE 扇出 + 断线回放）。
//!
//! 契约见 `roostbot_frame` 的六条；本文件只记**实现取舍**。
//!
//! # 布局
//!
//! ```text
//! stream  RUN_{run_id}       subject frames.{run_id}   max_age = 保留期，max_msgs = 10000
//! KV      threads            key {thread_id} → {run_id, at}
//! ```
//!
//! - 一个 run 一条 stream：stream sequence 天然就是 per-run 的帧序号（从 1 起、严格递增），
//!   不会和别的 run 串号。
//! - `open` 立刻 `get_or_create_stream`（**不是**懒到首帧）：SSE 往往在首帧之前就连接，
//!   流不存在会让它拿到 404；同时往 KV `threads.{thread_id}` 写 `{run_id, at}`。
//! - `retire_later`：`max_age` 是兜底（消息过期），保留期后再显式 `delete_stream` 回收
//!   流对象；`remove` 立即删流。KV 指针不删——`latest_for_thread` 要能跨 run 回答
//!   "这个线程最近跑过哪个"。
//!
//! # seq 从哪来（服务端 sequence vs 自增）
//!
//! JetStream 的 stream sequence 在**发布落盘时**由服务端分配，客户端无法在发布前声明
//! "我要用第 N 号"。所以：
//!
//! 1. 发布前把 `Frame::seq` 改写成**预测值** = 本 worker 上一次 ack 的 sequence + 1。
//!    发布是单条命令循环串行的（见下），单发布者时预测=实际，落盘的 payload 自带正确 seq。
//! 2. 订阅侧**以消息 metadata 的 `stream_sequence` 为准**重写 `Frame::seq`
//!    （`Message::info().stream_sequence`）。并发发布 / 进程重启 / 流重建导致的预测失配
//!    只会让落盘值过期，投递值永远等于服务端分配的 sequence——"订阅方按 seq 去重/续传"
//!    这条契约因此成立。
//!
//! 不用 KV `INCR` 自己发号：多一个计数器就多一份可能与 stream sequence 漂移的真相，
//! 漂移后 `after` 续传与去重同时失效。
//!
//! # 回放与实时之间为什么不漏帧
//!
//! `subscribe(after)` 建**一个** ephemeral pull consumer：
//! `deliver_policy = by_start_sequence(after + 1)`。
//!
//! 1. 先取 `stream.info().last_sequence` 作为回放边界 `boundary`；
//! 2. 用同一个 consumer `fetch` 最多 `boundary - start + 1` 条消息：`seq <= boundary` 的
//!    进 `replay`，fetch 期间新到（`seq > boundary`）的直接进实时广播；
//! 3. fetch 结束后**不换 consumer**，继续 `messages()` 流式拉取，转发进同一个
//!    `broadcast::Sender`。
//!
//! 消费游标只由 ack 前进：回放用掉的消息 ack 掉，实时从游标之后接着投递，中间没有
//! "关旧订阅、开新订阅"的窗口。广播通道在 fetch 之前就建好，所以 fetch 期间产出的帧
//! 也不会丢（只可能因慢订阅者 `Lagged`，契约允许）。外部实现是**至少一次**：游标
//! 重投可能重复，订阅方按 seq 去重。
//!
//! # 同步 trait ↔ 异步 NATS
//!
//! `FrameBus` 是同步 trait，NATS 是异步的：
//!
//! - 连接期起**一条专属线程**，里面跑一个 current-thread tokio runtime；所有 NATS I/O
//!   只在这条线程上发生，所以调用方阻塞等待不会把 NATS 的 reactor 一起堵死。
//! - `emit` 只把命令塞进无界队列（热路径不阻塞），worker 以**串行 + 等 ack** 的顺序
//!   发布，从而保证"先 emit 后 subscribe 一定能回放到"。
//! - `open` / `subscribe` / `emit_live` / `latest_for_thread` 需要同步返回结果，会以
//!   **同步等待**（默认 5s 超时）换取跨线程结果。`emit_live` 必须等服务端 ack 才能知道
//!   seq（见上），这是它唯一的阻塞点。
//! - 运行期发布失败只 `tracing::warn!`，绝不影响回合（契约 3）。
//!
//! # 保留期
//!
//! `ROOSTBOT_FRAMES_RETAIN_SECS`（默认 300s）同时是 stream 的 `max_age` 与
//! `retire_later` 的延迟。注意 `max_age` 按消息年龄计算：超过保留期的长回合，早期帧会在
//! 回合仍在跑时就过期（SSE 断线回放只能拿到最近一段，调用方回落 `GET /threads/{id}`）。
//! 需要"长回合也全量回放"时调大这个值，代价是 NATS 存储。

use std::sync::Arc;
use std::time::Duration;

use roostbot_frame::{FrameBus, FramesError};

mod bus;
mod worker;

use bus::NatsFrameBus;

/// 默认保留期：与进程内实现的 `RETAIN_AFTER_FINISH`（5 分钟）对齐。
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(300);
/// 默认单 run 保留帧数：与进程内实现的 `MAX_RETAINED_FRAMES` 对齐。
pub const DEFAULT_MAX_FRAMES: usize = 10_000;
/// 每个订阅的实时广播缓冲。慢订阅者收到 `Lagged` 是特性（契约 2），不是错误。
pub const DEFAULT_CHANNEL_CAPACITY: usize = 512;

/// NATS 帧总线的可调参数（部署默认值见 [`DEFAULT_RETENTION`] 等）。
#[derive(Debug, Clone)]
pub struct NatsFramesConfig {
    /// 保留期：stream 的 `max_age`，也是 `retire_later` 显式删流的延迟。
    pub retention: Duration,
    /// 单 run 保留的帧上限（stream 的 `max_msgs`），超出后丢最旧的。
    pub max_frames: usize,
    /// 每个订阅的实时广播缓冲容量。
    pub channel_capacity: usize,
}

impl Default for NatsFramesConfig {
    fn default() -> Self {
        Self {
            retention: DEFAULT_RETENTION,
            max_frames: DEFAULT_MAX_FRAMES,
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
        }
    }
}

/// 连接 NATS 并返回总线。启动期调用：连不上就快速失败。
///
/// URL 形如 `nats://127.0.0.1:4222`（多个地址用逗号分隔交给 async-nats）。服务端必须
/// 开了 JetStream（`nats-server -js`）。保留期可用 `ROOSTBOT_FRAMES_RETAIN_SECS` 覆盖。
///
/// # Errors
/// 连接/认证失败、JetStream 未启用、KV 桶创建失败 → [`FramesError::Unavailable`]；
/// `ROOSTBOT_FRAMES_RETAIN_SECS` 取值非法 → [`FramesError::Config`]。
pub async fn connect(url: &str) -> Result<Arc<dyn FrameBus>, FramesError> {
    let config = NatsFramesConfig {
        retention: retention_from_env()?,
        ..NatsFramesConfig::default()
    };
    connect_with(url, config).await
}

/// 同 [`connect`]，但显式给出保留期等参数（测试用，避免改全局 env）。
///
/// # Errors
/// 同 [`connect`] 的连接类错误。
pub async fn connect_with(
    url: &str,
    config: NatsFramesConfig,
) -> Result<Arc<dyn FrameBus>, FramesError> {
    let bus = NatsFrameBus::start(url, config).await?;
    Ok(Arc::new(bus))
}

fn retention_from_env() -> Result<Duration, FramesError> {
    match std::env::var("ROOSTBOT_FRAMES_RETAIN_SECS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let secs = raw.trim().parse::<u64>().map_err(|_| {
                FramesError::Config(format!("ROOSTBOT_FRAMES_RETAIN_SECS 不是整数秒：{raw}"))
            })?;
            Ok(Duration::from_secs(secs))
        }
        _ => Ok(DEFAULT_RETENTION),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_in_process_retention() {
        let config = NatsFramesConfig::default();
        assert_eq!(config.retention, Duration::from_secs(300));
        assert_eq!(config.max_frames, 10_000);
        assert_eq!(config.channel_capacity, 512);
    }
}

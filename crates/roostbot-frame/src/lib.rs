//! 在飞回合的事件总线**契约**（实现见 `roostbot-frame-redis` / `roostbot-frame-nats`）。
//!
//! 抽出来是为了一个具体的债：SSE 扇出默认只在进程内（内存实现）。多 worker 时
//! 客户端可能连到 A、run 跑在 B，A 的订阅收不到任何帧。换实现时只需要满足本文件
//! 的契约，`spawn_run`、SSE 路由、子代理等待逻辑都不用动。
//!
//! 契约（六条，所有实现必须逐条对齐）：
//!
//! 1. **序号单调**：同一 run 的 `Frame::seq` 严格递增，从 1 起；`after` 是"只发 seq > after"。
//! 2. **回放 + 实时**：`subscribe(after)` 先给回放（`seq > after`），再接实时；
//!    两者之间不能漏帧。
//! 3. **没有订阅者不算错**：`emit` 在无人订阅时必须成功（回合不能因为没人看而失败）。
//! 4. **run 结束后仍可回放一段时间**（由 `retire_later` 控制）。
//! 5. **可丢弃**：这是传输层不是真相（ADR 0003/0013，真相在 `items`）。保留期后
//!    `subscribe` 返回 `None`，调用方必须能回落到 `GET /threads/{id}`。
//! 6. **`emit_live` 的序号由总线分配**：调用方拿不到 `WireMapper`，但帧的游标必须
//!    与引擎写出的帧同一条单调序列。
//!
//! 外部实现额外要接受**至少一次**投递：重放时可能出现重复帧，订阅方按 `seq` 去重即可
//! （SSE 的 `id:` 就是 seq，浏览器不会把重复 id 当新帧）。

use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Frame, Notification};
use tokio::sync::broadcast;

/// 一次订阅的两段：先回放，再实时。
pub struct FrameSubscription {
    /// `seq > after` 的历史帧（按 seq 升序）。
    pub replay: Vec<Frame>,
    /// 之后的实时帧。慢订阅者会收到 `Lagged`——这是特性，不是错误。
    pub live: broadcast::Receiver<Frame>,
}

/// 事件总线。见模块文档的六条契约。
pub trait FrameBus: Send + Sync {
    fn open(&self, thread_id: ThreadId, run_id: RunId);
    fn emit(&self, run_id: RunId, frame: Frame);
    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame>;
    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription>;
    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId>;
    fn retire_later(&self, run_id: RunId);
    fn remove(&self, run_id: RunId);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 总线后端的启动错误：配置写错 / 连不上 / 协议不匹配。
#[derive(Debug, thiserror::Error)]
pub enum FramesError {
    /// 配置缺失或取值未知。
    #[error("帧总线配置错误：{0}")]
    Config(String),
    /// 连接/认证失败（启动即失败，不做事后降级）。
    #[error("帧总线连接失败：{0}")]
    Unavailable(String),
    /// 该后端尚未实现（脚手架阶段）。
    #[error("帧总线后端尚未实现：{0}")]
    NotImplemented(&'static str),
}

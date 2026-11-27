//! 在飞回合的**事件总线抽象**。
//!
//! 今天只有 [`MemoryFrameBus`]（进程内 `tokio::broadcast` + 回放缓冲）。抽出来是为了
//! 一个具体的、迟早要还的债：**SSE 扇出现在只在一个进程里**。多 worker 部署时，
//! 客户端可能连到 A、run 跑在 B，A 的订阅收不到任何帧。
//!
//! 换实现时（NATS JetStream / Redis Streams）只需要满足本文件的契约，
//! `spawn_run`、SSE 路由、子代理等待逻辑都不用动。
//!
//! 契约（`MemoryFrameBus` 已按此实现，外部实现在接入前逐条对齐）：
//!
//! 1. **序号单调**：同一 run 的 `Frame::seq` 严格递增，从 1 起；`after` 是"只发 seq > after"。
//! 2. **回放 + 实时**：`subscribe(after)` 先给回放（`seq > after`），再接实时；
//!    两者之间不能漏帧（先订阅再取回放，或反之，由实现自己保证不丢/不重）。
//! 3. **没有订阅者不算错**：`emit` 在无人订阅时必须成功（回合不能因为没人看而失败）。
//! 4. **run 结束后仍可回放一段时间**（内存实现 5 分钟），由 `retire_later` 控制。
//! 5. **可丢弃**：这是传输层不是真相（ADR 0003，真相在 `items`）。实现可以丢帧、
//!    可以在保留期后 404，调用方必须能回落到 `GET /threads/{id}`。
//! 6. **`emit_live` 的序号由总线分配**：调用方（子代理完成通知）拿不到 `WireMapper`，
//!    但帧的游标必须与引擎写出的帧同一条单调序列。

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
    /// 为一个新 run 建通道。重复 `open` 同一个 run 是幂等的（覆盖旧通道）。
    fn open(&self, thread_id: ThreadId, run_id: RunId);

    /// 发布一帧（引擎经 `AgentSink` 出来的帧）。
    fn emit(&self, run_id: RunId, frame: Frame);

    /// 追加一条**运行期之外**的通知并广播，序号由总线分配。
    ///
    /// 通道已退役时返回 `None`，调用方只落库即可。
    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame>;

    /// 订阅。`None` = run 不存在或已过保留期。
    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription>;

    /// 该线程最近的 run（前端不带 `run_id` 时用）。
    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId>;

    /// 回合结束：保留一段时间供回放，之后丢弃。
    fn retire_later(&self, run_id: RunId);

    /// 立即移除（测试与运维用）。
    fn remove(&self, run_id: RunId);

    /// 在飞通道数（健康检查/测试）。
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

//! NATS JetStream 实现的帧总线（脚手架：实现待填）。
//!
//! 设计（见 `docs/design/frame-bus.md`）：
//! - `open`  → KV/`thread.{id}.latest` 记录最近 run
//! - `emit`  → JetStream publish 到 `runs.{run_id}`；**服务端分配的 stream sequence 就是帧 seq**
//! - `after` → JetStream consumer 从 seq+1 开始回放，再 push 订阅接实时
//! - `retire_later` → stream 的 `max_age` 兜底

use std::sync::Arc;

use roostbot_frame::{FrameBus, FramesError};

/// 连接 NATS 并返回总线。启动期调用：连不上就快速失败。
pub async fn connect(url: &str) -> Result<Arc<dyn FrameBus>, FramesError> {
    let _ = url;
    Err(FramesError::NotImplemented("nats"))
}

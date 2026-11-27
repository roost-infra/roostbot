//! Redis Streams 实现的帧总线（脚手架：实现待填）。
//!
//! 设计（见 `docs/design/frame-bus.md`）：
//! - `open`  → `thread:{id}:latest` 记住该线程最近 run；run 的流在首次 emit 时创建
//! - `emit`  → `XADD runs:{run_id} * seq <n> frame <json>`，`EXPIRE` 兜底
//! - `after` → `XRANGE runs:{run_id} (after +` 回放，再 `XREAD BLOCK` 接实时
//! - `retire_later` → `EXPIRE runs:{run_id} <保留期>`

use std::sync::Arc;

use roostbot_frame::{FrameBus, FramesError};

/// 连接 Redis 并返回总线。启动期调用：连不上就快速失败。
pub async fn connect(url: &str) -> Result<Arc<dyn FrameBus>, FramesError> {
    let _ = url;
    Err(FramesError::NotImplemented("redis"))
}

//! 前后端之间的**线上契约**。
//!
//! 规则：这个 crate 只放"跨进程可见的形状"——SSE 帧、事件 payload、请求/响应 DTO。
//! 任何改动都要当成破坏性变更对待（前端已按此实现）。

pub mod event;
pub mod sse;

pub use event::{Event, Frame, Lane, RunStatus};
pub use sse::{encode_frame, frame_id};

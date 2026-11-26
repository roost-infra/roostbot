//! 前后端之间的**线上契约**。
//!
//! 对象模型照搬 Codex 的 thread / turn / item（见 `docs/adr/0008-item-model.md`）：
//! 前端的渲染单元是 **item**（有稳定 id 与生命周期），不是一个扁平的事件流。
//!
//! 规则：这个 crate 只放"跨进程可见的形状"。任何改动都要当成破坏性变更对待。

pub mod item;
pub mod notification;
pub mod runtime;
pub mod sse;

pub use item::{Item, ItemId, ItemKind, ItemStatus, Thread, Turn, TurnStatus};
pub use notification::{Frame, Notification};
pub use runtime::{
    ImagesCapability, PermissionsCapability, RuntimeAuth, RuntimeCapabilities, RuntimeKind,
    RuntimeScope, RuntimeSummary, RuntimesResponse, ToolsCapability,
};
pub use sse::{encode_frame, frame_id};

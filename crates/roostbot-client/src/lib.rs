//! 类型安全的客户端（骨架）。
//!
//! 存在的理由（抄 Codex 的 `app-server-client`）：把"调用自己"变成**库调用**而不是手拼 HTTP。
//! 受益者：契约测试、worker 调 api、将来的 CLI / SDK。
//!
//! 分层：
//!
//! ```text
//! Client<T: Transport>   业务方法（health / post_message / run / events）
//!   └─ Transport         HTTP 的实际实现（现在只有测试替身；将来接 reqwest）
//!        └─ paths/DTO    纯函数与类型，无 I/O
//! ```
//!
//! **传输层故意留空**：这一阶段只到骨架，真接 HTTP 时实现一个 `ReqwestTransport` 即可，
//! 上层代码不用动。

pub mod client;
pub mod dto;
pub mod paths;
pub mod transport;

pub use client::Client;
pub use dto::{ApiErrorBody, HealthView, RunView, TurnAccepted};
pub use transport::{RecordingTransport, Transport, TransportError, UnavailableTransport};

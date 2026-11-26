//! 类型安全的客户端（骨架）。
//!
//! 存在的理由（抄 Codex 的 `app-server-client`）：把"调用自己"变成**库调用**而不是手拼 HTTP。
//! 受益者：契约测试、worker 调 api、将来的 CLI / SDK。
//!
//! 分层：
//!
//! ```text
//! Client<T: Transport>   业务方法（health / post_message / run / events）
//!   └─ Transport         HTTP 实现（测试替身；feature = "http" 时是 reqwest）
//!        └─ paths/DTO    纯函数与类型，无 I/O
//! ```
//!
//! **传输层默认不引入 HTTP 依赖**：`default = []`，只有打开 `http` feature 才编译
//! `reqwest`（`cargo check -p roostbot-client --all-features` 可验证）。
//! 骨架替身 `UnavailableTransport` 仍在，测试与不需要网络的场景零依赖可用。

pub mod client;
pub mod dto;
pub mod paths;
pub mod transport;

#[cfg(feature = "http")]
pub mod reqwest_transport;

pub use client::Client;
pub use dto::{ApiErrorBody, HealthView, RunView, TurnAccepted};
#[cfg(feature = "http")]
pub use reqwest_transport::ReqwestTransport;
pub use transport::{RecordingTransport, Transport, TransportError, UnavailableTransport};

//! 可观测的**契约侧**（K 面）：指标名 / label / 桶、[`Telemetry`] 句柄、SSE 守卫、配置类型。
//!
//! # 为什么它和导出器分开
//!
//! 这个 crate **零 IO**：不建 provider、不导出、不绑端口。部署侧（OTLP exporter、
//! `/metrics` 服务器、axum 中间件、tracing JSON 层）在 `roostbot-telemetry-otlp`（D 面）。
//!
//! 拆开的理由是可测量的：harness 的 4 个 crate（agent / wire / compaction / history）
//! 都依赖这里，而它们**只需要指标名**。合成一个 crate 的后果是
//! `axum` + `opentelemetry-otlp` 出现在 harness 的传递闭包里——"harness 不碰网络"
//! 这条规则就此失效（见 `reviews/roostbot-harness/06-plane-split-plan.md` V9）。
//!
//! 句柄的注入方向是**从外往里**：部署侧的 `init()` 建好 meter 后调
//! [`Telemetry::from_meter`]；未配置时就是 [`Telemetry::disabled`]（全部 no-op）。
//!
//! # 目录
//!
//! - [`config`]：配置与解析（no-op 判定 / 默认指标端口）；
//! - [`metrics`]：指标名 / label / 桶，以及 [`Telemetry`] 句柄；
//! - [`sse`]：SSE 连接守卫，以及"哪些路由是 SSE"的判定。
//!
//! 指标目录与"实现状态"见仓库的 `docs/design/observability.md`。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod metrics;
pub mod sse;

pub use config::{TelemetryConfig, TelemetryError};
pub use metrics::{RunSource, Telemetry};
pub use sse::{SseGuard, is_sse_route};

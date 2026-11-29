//! 可观测：**OTLP trace 导出 + Prometheus 文本指标 + 日志↔trace 上下文**。
//!
//! # 一句话
//!
//! 未配置 = no-op；配置了就把 trace 送去 Tempo（OTLP/HTTP），把指标开在
//! `ROOSTBOT_METRICS_ADDR`（按 service 默认 9092/9093/9094）让同机的 Prometheus 抓，
//! stdout JSON 日志再带上 `trace_id` / `span_id` 与 trace 对齐。
//!
//! # 快速接入（`apps/server` / `apps/worker` / `apps/gateway`）
//!
//! ```ignore
//! let config = roostbot_telemetry::TelemetryConfig::from_env("roostbot-api");
//! let guard = roostbot_telemetry::init(&config)?;   // 未配置时 no-op
//! roostbot_telemetry::init_tracing(&settings.log_filter, &guard);
//! let state = AppState::builder(settings, db)
//!     .with_telemetry(guard.telemetry())
//!     .build();
//! // ... 服务退出时：
//! guard.shutdown()?;
//! ```
//!
//! # 环境变量
//!
//! | 变量 | 作用 | 默认 |
//! |---|---|---|
//! | `OTEL_EXPORTER_OTLP_ENDPOINT` | OTLP/HTTP trace 端点（Tempo 4318 同机）| 不导出 |
//! | `ROOSTBOT_METRICS_ADDR` | 文本指标监听地址；`1`/`true` 用**按 service 的默认端口** | 不开启 |
//! | `ROOSTBOT_OTEL_SAMPLE` | 采样率 `0..=1` | `0.1` |
//! | `ROOSTBOT_ENV` | `deployment.environment` | `dev` |
//!
//! 默认指标端口（同机部署各占一个，避免抢端口）：
//! `roostbot-api` → `127.0.0.1:9092`、`roostbot-worker` → `127.0.0.1:9093`、
//! `roostbot-gateway` → `127.0.0.1:9094`，其它 service 回退 9092；
//! 显式写 `host:port` 时以显式地址为准。
//!
//! **只有**两个出口都没配置时才 no-op：`OTEL_EXPORTER_OTLP_ENDPOINT` 与
//! `ROOSTBOT_METRICS_ADDR` 都没设 → 不装 exporter、不绑端口、不 panic。
//!
//! # 日志 ↔ trace
//!
//! `init_tracing` 输出的 JSON 日志在最前面带 `trace_id` / `span_id`（span 上下文
//! 存在时）；配置了 OTLP 时与导出的 trace 一致，没配置时由 tracing span 生成。
//! 其余字段形状与第一批一致（Loki 消费者不受影响）；无 span 的事件不注键。
//!
//! # 目录
//!
//! - [`config`]：配置与解析（no-op 判定 / 默认指标端口）；
//! - [`metrics`]：指标名 / label / 桶，以及 [`Telemetry`] 句柄；
//! - [`http`]：axum 中间件（RED / in-flight；route 用 `MatchedPath` 模板）；
//! - [`sse`]：SSE 连接守卫（连接数 / 存活时长 / 慢消费者 / 断开原因）；
//! - `init` / `server`：provider、exporter、`/metrics` 服务器与 tracing 层。
//!
//! 指标目录与"实现状态"见仓库的 `docs/design/observability.md`。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod http;
pub mod metrics;
pub mod sse;

mod init;
mod logfmt;
mod server;

pub use config::{TelemetryConfig, TelemetryError};
pub use init::{SERVICE_VERSION, TelemetryGuard, init, init_tracing};
pub use metrics::{RunSource, Telemetry};
pub use sse::SseGuard;

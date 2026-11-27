//! 可观测第一批：**OTLP trace 导出 + Prometheus 文本指标 + 进程指标**。
//!
//! # 一句话
//!
//! 未配置 = no-op；配置了就把 trace 送去 Tempo（OTLP/HTTP），把指标开在
//! `ROOSTBOT_METRICS_ADDR`（默认 `127.0.0.1:9092`）让同机的 Prometheus 抓。
//!
//! # 快速接入（`apps/server` / `apps/worker`）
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
//! | `ROOSTBOT_METRICS_ADDR` | 文本指标监听地址；`1`/`true` 用默认端口 | 不开启 |
//! | `ROOSTBOT_OTEL_SAMPLE` | 采样率 `0..=1` | `0.1` |
//! | `ROOSTBOT_ENV` | `deployment.environment` | `dev` |
//!
//! **只有**两个出口都没配置时才 no-op：`OTEL_EXPORTER_OTLP_ENDPOINT` 与
//! `ROOSTBOT_METRICS_ADDR` 都没设 → 不装 exporter、不绑端口、不 panic。
//!
//! # 目录
//!
//! - [`config`]：配置与解析（no-op 判定所需的一切）；
//! - [`metrics`]：指标名 / label / 桶，以及 [`Telemetry`] 句柄；
//! - [`http`]：axum 中间件（RED / in-flight；route 用 `MatchedPath` 模板）；
//! - [`sse`]：SSE 连接守卫（连接数 / 存活时长 / 慢消费者 / 断开原因）；
//! - `init` / `server`：provider、exporter 与 `/metrics` 服务器。
//!
//! 指标目录与"实现状态"见仓库的 `docs/design/observability.md`。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod http;
pub mod metrics;
pub mod sse;

mod init;
mod server;

pub use config::{TelemetryConfig, TelemetryError};
pub use init::{SERVICE_VERSION, TelemetryGuard, init, init_tracing};
pub use metrics::{RunSource, Telemetry};
pub use sse::SseGuard;

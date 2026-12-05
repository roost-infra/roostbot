//! 可观测的**部署侧**（D 面）：provider、OTLP/HTTP 导出、`/metrics` 服务器、
//! tracing JSON 层、axum RED 中间件。
//!
//! K 面（`roostbot-telemetry`）只有指标名与句柄；这里才是真正碰网络、绑端口、
//! 装 tracing subscriber 的地方。**装配方（`apps/*`）只依赖本 crate**：
//! [`init`] / [`init_tracing`] / [`http::track`] 在这里，K 的类型也从这里
//! 一并 `pub use` 出去，不必同时 import 两个 crate。
//!
//! # 快速接入（`apps/server` / `apps/worker` / `apps/gateway`）
//!
//! ```ignore
//! let config = roostbot_telemetry_otlp::TelemetryConfig::from_env("roostbot-api");
//! let guard = roostbot_telemetry_otlp::init(&config)?;   // 未配置时 no-op
//! roostbot_telemetry_otlp::init_tracing(&settings.log_filter, &guard);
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
//! `roostbot-gateway` → `127.0.0.1:9094`，其它 service 回退 9092。
//!
//! **只有**两个出口都没配置时才 no-op：不装 exporter、不绑端口、不 panic。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod http;

mod init;
mod logfmt;
mod server;

pub use init::{SERVICE_VERSION, TelemetryGuard, init, init_tracing};
// K 面的类型一并导出：装配方只依赖本 crate。
pub use roostbot_telemetry::*;

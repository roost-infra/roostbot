//! 初始化：trace exporter / meter provider / `/metrics` 服务器 / tracing 层。
//!
//! # no-op 的唯一判断点
//!
//! ```ignore
//! if trace_endpoint.is_none() && metrics_addr.is_none() {
//!     return Ok(TelemetryGuard::disabled());
//! }
//! ```
//!
//! 也就是"`OTEL_EXPORTER_OTLP_ENDPOINT` 与 `ROOSTBOT_METRICS_ADDR` 都没设"时：
//! 不构造 exporter、不绑定端口、不安装全局 provider、不启动线程，`Telemetry` 句柄
//! 是 disabled——测试因此零依赖，`cargo test` 不需要 collector。
//!
//! `ROOSTBOT_METRICS_ADDR=1|true|default` 时端口按 service 取，避免同机抢端口：
//! `roostbot-api` → 9092、`roostbot-worker` → 9093、`roostbot-gateway` → 9094，
//! 其它 service 回退 9092（见 [`roostbot_telemetry::config::default_metrics_addr`]）。
//!
//! # 启动顺序（这条很重要）
//!
//! instrument 一旦创建就绑定创建时的 meter provider。所以必须：
//!
//! ```text
//! TelemetryConfig::from_env(...) → init(...) → AppState::builder(...).with_telemetry(...)
//! ```
//!
//! 先 `init` 再建 `AppState`；反过来会拿到 no-op meter，指标永远为零。
//!
//! # trace 传输
//!
//! OTLP/HTTP（`http-proto`）+ `reqwest-blocking-client`。**不引入 tonic**：
//! gRPC 会把 tonic/prost 的编译开销和 TLS 栈拖进来，收益只是少一次 HTTP 序列化。
//! 47.90 的 Tempo 同时开 4318（HTTP），所以走 HTTP 即可：
//!
//! ```text
//! OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318   # 自动补 /v1/traces
//! ```
//!
//! # 关停
//!
//! `main` 在退出前调用 [`TelemetryGuard::shutdown`]：先 flush batch span processor，
//! 再 shutdown 两个 provider，最后停 `/metrics`。`Drop` 也会兜底调用一次（幂等）。
//!
//! # 日志 ↔ trace
//!
//! [`init_tracing`] 装的是自定义 JSON formatter（`crate::logfmt`）：stdout 每行日志
//! 在**有 span 上下文时**顶层多出 `trace_id` / `span_id`，其余字段（`timestamp` /
//! `level` / `fields` / `target` / `span` / `spans`）与第一批逐字一致。
//!
//! - 配置了 OTLP 导出器：id 取自 `tracing-opentelemetry` 的 span context，
//!   与 Tempo 里导出的 trace 对得上；
//! - 没配置时：由后备 layer 给每个 span 生成 id，同一请求的日志仍可按 trace 串起来；
//! - 没有 span 的事件：不注键，输出形状不变。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use opentelemetry::KeyValue;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
use tracing_subscriber::EnvFilter;

use crate::logfmt::{TraceIdLayer, json_fmt_layer};
use crate::server::{MetricsServer, ProcessMetrics};
use roostbot_telemetry::Telemetry;
use roostbot_telemetry::config::{
    TelemetryConfig, TelemetryError, clamp_sampler, metrics_addr_from_env,
};

/// 服务版本：与 workspace 版本一致。
pub const SERVICE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 初始化结果。持有 provider 与服务器句柄，**必须**活到进程退出。
///
/// `TelemetryGuard::shutdown()` 幂等；`Drop` 也会兜底 flush 一次。
pub struct TelemetryGuard {
    telemetry: Telemetry,
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    metrics_server: Option<MetricsServer>,
    shutdown_called: AtomicBool,
}

impl TelemetryGuard {
    /// 未配置：所有信号都是 no-op。
    fn disabled() -> Self {
        Self {
            telemetry: Telemetry::disabled(),
            tracer_provider: None,
            meter_provider: None,
            metrics_server: None,
            shutdown_called: AtomicBool::new(false),
        }
    }

    /// 指标句柄（`AppState` 持有它，传给中间件 / 回合 / worker）。
    ///
    /// 未配置时是 [`Telemetry::disabled`]，所有打点是 no-op。
    #[must_use]
    pub fn telemetry(&self) -> Telemetry {
        self.telemetry.clone()
    }

    /// tracing 层用的 tracer。未配置 trace 时是 `None`。
    #[must_use]
    pub fn tracer(&self) -> Option<SdkTracer> {
        self.tracer_provider
            .as_ref()
            .map(|provider| provider.tracer("roostbot"))
    }

    /// `/metrics` 实际监听地址（未开启时 `None`）。
    #[must_use]
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_server.as_ref().map(MetricsServer::addr)
    }

    /// 是否装有 exporter（trace 或 metrics 任一）。
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.tracer_provider.is_some() || self.meter_provider.is_some()
    }

    /// flush 后关停。幂等（重复调用直接成功）。
    ///
    /// `main` 在优雅关停的最后调用它；失败只表示"最后一批 span 可能没送出去"，
    /// 不该影响退出码——所以调用方可以只记日志。
    pub fn shutdown(&self) -> Result<(), TelemetryError> {
        if self.shutdown_called.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(server) = &self.metrics_server {
            server.stop();
        }
        let mut errors = Vec::new();
        if let Some(provider) = &self.tracer_provider {
            if let Err(err) = provider.force_flush() {
                errors.push(format!("trace flush: {err}"));
            }
            if let Err(err) = provider.shutdown() {
                errors.push(format!("trace shutdown: {err}"));
            }
        }
        if let Some(provider) = &self.meter_provider {
            if let Err(err) = provider.force_flush() {
                errors.push(format!("metrics flush: {err}"));
            }
            if let Err(err) = provider.shutdown() {
                errors.push(format!("metrics shutdown: {err}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(TelemetryError::Shutdown(errors.join("; ")))
        }
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Err(err) = self.shutdown() {
            tracing::warn!(error = %err, "telemetry 关停失败");
        }
    }
}

/// 初始化 telemetry。**未配置时 no-op**（见模块文档）。
///
/// 返回 `Err` 只表示"显式配置了但装不上"：端点非法、端口被占、exporter 构造失败。
/// 那种情况让启动失败比带着半套可观测性跑更诚实。
pub fn init(config: &TelemetryConfig) -> Result<TelemetryGuard, TelemetryError> {
    let trace_endpoint = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_owned);
    let metrics_addr = metrics_addr_from_env(&config.service)?;

    // ---- no-op 的唯一判断点 ----
    // 两个出口都没配置：不装 exporter、不绑端口、不安装 provider。
    if trace_endpoint.is_none() && metrics_addr.is_none() {
        return Ok(TelemetryGuard::disabled());
    }

    let resource = build_resource(config);

    // ---- 指标 ----
    let mut telemetry = Telemetry::disabled();
    let mut meter_provider = None;
    let mut metrics_server = None;
    if let Some(addr) = metrics_addr {
        let registry = prometheus::Registry::new();
        // 名字里已经带单位与 `_total`：三个 without 让输出**逐字等于**目录里的名字。
        // scope 标签关掉：`otel_scope_name` 对排查没价值，只会多一个 label。
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .without_units()
            .without_counter_suffixes()
            .scope_info_enabled(false)
            .build()
            .map_err(|err| TelemetryError::Metrics(err.to_string()))?;
        let provider = SdkMeterProvider::builder()
            .with_reader(exporter)
            .with_resource(resource.clone())
            .build();
        opentelemetry::global::set_meter_provider(provider.clone());
        telemetry = Telemetry::from_meter(&provider.meter("roostbot"));

        // 进程指标：recorder 是进程级单例，装不上就跳过（业务指标不受影响）。
        let process = ProcessMetrics::install().map(std::sync::Arc::new);
        metrics_server = Some(MetricsServer::spawn(addr, registry, process)?);
        meter_provider = Some(provider);
    }

    // ---- trace ----
    let mut tracer_provider = None;
    if let Some(endpoint) = trace_endpoint {
        validate_endpoint(&endpoint)?;
        let exporter = SpanExporter::builder()
            .with_http()
            .with_endpoint(traces_endpoint(&endpoint))
            .build()
            .map_err(|err| TelemetryError::Trace(err.to_string()))?;
        // 默认 10%；父级已采样则跟随父级（ParentBased）。
        let sampler = Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(clamp_sampler(
            config.sampler,
        ))));
        let provider = SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_sampler(sampler)
            .with_resource(resource)
            .build();
        opentelemetry::global::set_tracer_provider(provider.clone());
        tracer_provider = Some(provider);
    }

    Ok(TelemetryGuard {
        telemetry,
        tracer_provider,
        meter_provider,
        metrics_server,
        shutdown_called: AtomicBool::new(false),
    })
}

/// tracing 初始化：JSON 日志（stdout，被 Promtail 采集）+ 可选 OTel 层。
///
/// 日志行与第一批的 `tracing_subscriber::fmt().json()` 逐字一致，只在**有 span
/// 上下文时**顶层多出 `trace_id` / `span_id`（见模块文档的"日志 ↔ trace"）。
/// 配置了 trace 时每个 `tracing` span 同时进 OTLP（Tempo），日志里的 id 就是
/// 导出 trace 的 id。
///
/// 用 `try_init`：重复初始化（测试 / 二次调用）只打一条 eprintln，不 panic。
pub fn init_tracing(filter: &str, guard: &TelemetryGuard) {
    use tracing_subscriber::prelude::*;

    let env_filter = EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new("info"));
    let tracer = guard.tracer();
    // 装不了 OTel 层时，id 由后备 layer 生成（同一 trace 内可串）。
    let fmt_layer = json_fmt_layer(std::io::stdout, tracer.is_some());

    if let Some(tracer) = tracer {
        let result = tracing_subscriber::registry()
            .with(env_filter)
            .with(fmt_layer)
            .with(TraceIdLayer::Otel(std::sync::OnceLock::new()))
            .with(tracing_opentelemetry::layer().with_tracer(tracer))
            .try_init();
        if let Err(err) = result {
            eprintln!("初始化 tracing（含 OTel 层）失败: {err}");
        }
    } else if let Err(err) = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .with(TraceIdLayer::Local)
        .try_init()
    {
        eprintln!("初始化 tracing 失败: {err}");
    }
}

/// 补上 OTLP/HTTP 的 signal 路径。
///
/// `opentelemetry-otlp` 只在从**环境变量**读端点时才自动补 `/v1/traces`；我们走的是
/// `with_endpoint`（配置已经解析成结构体），它按原样使用。Tempo 的 HTTP receiver
/// 在 4318 端口上只认 `/v1/traces`，所以这里显式补齐——再让运维写完整路径就太容易错了。
fn traces_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

/// OTLP 端点必须显式带 scheme：写错了启动就失败，而不是等第一批 span 才发现。
fn validate_endpoint(endpoint: &str) -> Result<(), TelemetryError> {
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"));
    match rest {
        Some(rest) if !rest.is_empty() && !rest.starts_with('/') => Ok(()),
        _ => Err(TelemetryError::Trace(format!(
            "OTLP 端点必须是 http(s)://host[:port] 形式: {endpoint}"
        ))),
    }
}

/// 服务身份：`service.name` / `service.instance.id` / `deployment.environment` /
/// `service.version`（见 `docs/design/observability.md` 的"服务身份"）。
fn build_resource(config: &TelemetryConfig) -> Resource {
    Resource::builder()
        .with_service_name(config.service.clone())
        .with_attribute(KeyValue::new("service.instance.id", instance_id()))
        .with_attribute(KeyValue::new("deployment.environment", config.env.clone()))
        .with_attribute(KeyValue::new("service.version", SERVICE_VERSION))
        .build()
}

/// `{hostname}-{pid}`：同一台机器多副本 / 重启后可区分。
///
/// hostname 从环境读（容器里 Docker 会注入 `HOSTNAME`），读不到用 `unknown-host`。
/// 不 fork 子进程、不加依赖。
fn instance_id() -> String {
    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("HOST"))
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown-host".to_owned());
    format!("{hostname}-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    use opentelemetry::Key;

    use super::*;
    use roostbot_telemetry::config::{METRICS_ADDR_ENV, OTLP_ENDPOINT_ENV};

    /// 环境里显式配了出口时跳过（部署机器上跑测试不该起端口）。
    fn environment_is_unconfigured() -> bool {
        std::env::var(OTLP_ENDPOINT_ENV).is_err() && std::env::var(METRICS_ADDR_ENV).is_err()
    }

    /// 未配置 = no-op：不装 exporter、不绑端口、shutdown 也成功。
    #[test]
    fn init_without_any_config_is_a_noop() {
        if !environment_is_unconfigured() {
            return;
        }
        let guard = init(&TelemetryConfig::new("roostbot-test", "test")).expect("no-op 不该失败");
        assert!(!guard.enabled());
        assert!(!guard.telemetry().enabled());
        assert!(guard.tracer().is_none());
        assert!(guard.metrics_addr().is_none());
        guard.shutdown().expect("no-op shutdown");
        // 幂等：第二次直接成功。
        guard.shutdown().expect("幂等");
    }

    /// 配了 OTLP 端点但 collector 不在线也**不阻塞启动**：exporter 是懒发送的。
    #[test]
    fn trace_endpoint_does_not_need_a_live_collector_at_init() {
        let config = TelemetryConfig::new("roostbot-test", "test")
            .with_endpoint("http://127.0.0.1:4318")
            .with_sampler(0.0);
        let guard = init(&config).expect("构造 exporter 不该依赖 collector");
        assert!(guard.tracer().is_some());
        // sampler=0：shutdown 时没有 span 要 flush，不会等网络。
        let _ = guard.shutdown();
    }

    /// 非法端点要快速失败（而不是静默 no-op）。
    #[test]
    fn invalid_endpoint_fails_fast() {
        let config = TelemetryConfig::new("roostbot-test", "test").with_endpoint("not-a-url");
        assert!(init(&config).is_err());
    }

    /// 端点补 `/v1/traces`：根地址与完整地址都要落到同一个 signal 路径。
    #[test]
    fn trace_endpoint_gets_the_signal_path() {
        assert_eq!(
            traces_endpoint("http://127.0.0.1:4318"),
            "http://127.0.0.1:4318/v1/traces"
        );
        assert_eq!(
            traces_endpoint("http://127.0.0.1:4318/"),
            "http://127.0.0.1:4318/v1/traces"
        );
        assert_eq!(
            traces_endpoint("http://127.0.0.1:4318/v1/traces"),
            "http://127.0.0.1:4318/v1/traces"
        );
        assert_eq!(
            traces_endpoint("https://tempo.example.com/otlp"),
            "https://tempo.example.com/otlp/v1/traces"
        );
    }

    /// 服务身份四件套齐全，instance id 形如 `{host}-{pid}`。
    #[test]
    fn resource_carries_service_identity() {
        let resource = build_resource(&TelemetryConfig::new("roostbot-api", "prod"));
        assert_eq!(
            resource
                .get(&Key::from_static_str("service.name"))
                .map(|v| v.to_string()),
            Some("roostbot-api".to_owned())
        );
        assert_eq!(
            resource
                .get(&Key::from_static_str("deployment.environment"))
                .map(|v| v.to_string()),
            Some("prod".to_owned())
        );
        assert_eq!(
            resource
                .get(&Key::from_static_str("service.version"))
                .map(|v| v.to_string()),
            Some(SERVICE_VERSION.to_owned())
        );
        let instance = resource
            .get(&Key::from_static_str("service.instance.id"))
            .map(|v| v.to_string())
            .expect("instance id");
        assert!(
            instance.ends_with(&format!("-{}", std::process::id())),
            "{instance}"
        );
    }
}

//! 极简 `/metrics` 服务器（Prometheus 文本格式）。
//!
//! 两条数据源合并成一份文本：
//!
//! 1. **应用指标**：OTel SDK `MeterProvider` + `opentelemetry-prometheus`
//!    （registry 由我们自己持有，`TextEncoder` 编码）；
//! 2. **进程指标**：`metrics-process` 只能写 `metrics` facade，所以由
//!    `metrics-exporter-prometheus` 的 recorder 渲染，再拼在同一个响应里。
//!    两边指标名不重叠（`process_*` vs 业务名），Prometheus 能直接解析。
//!
//! 端口在 `init` 里**先 bind 再 spawn**：端口被占时启动快速失败，而不是等到第一次
//! 抓取才发现（47.90 上 9091/9101/8081 都被栈占了，我们默认用 9092/9093）。
//!
//! 抓取时**同步**调用一次 `metrics_process::Collector::collect()`：它读 `/proc`
//! 或 `libproc`，micro 级开销；比额外起一个后台线程每秒采样更划算，也保证上报的
//! 就是抓取那一刻的值。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use prometheus::{Encoder, Registry, TextEncoder};
use tokio::sync::oneshot;

use roostbot_telemetry::TelemetryError;

/// 进程指标：`metrics-process` 的 collector + Prometheus 渲染句柄。
pub(crate) struct ProcessMetrics {
    collector: metrics_process::Collector,
    handle: metrics_exporter_prometheus::PrometheusHandle,
}

impl ProcessMetrics {
    /// 安装全局 `metrics` recorder（**进程内只能成功一次**）。
    ///
    /// 安装失败（已经装过）不是致命错误：进程指标缺席，业务指标照常。
    pub(crate) fn install() -> Option<Self> {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        // 重复安装（测试 / 二次 init）时返回 Err，放弃进程指标但不 panic。
        if metrics::set_global_recorder(recorder).is_err() {
            tracing::debug!("metrics recorder 已安装，跳过进程指标");
            return None;
        }
        let collector = metrics_process::Collector::new("");
        collector.describe();
        Some(Self { collector, handle })
    }

    /// 抓取时刷新一次（值由 `metrics_process` 计算后写进 metrics facade）。
    fn collect(&self) {
        self.collector.collect();
    }

    /// 渲染 metrics facade 里的指标（目前只有进程指标）。
    fn render(&self) -> String {
        self.handle.render()
    }
}

/// `/metrics` 的共享状态。
#[derive(Clone)]
struct MetricsState {
    registry: Registry,
    process: Option<Arc<ProcessMetrics>>,
}

/// 运行中的 `/metrics` 服务器句柄：drop / `stop` 时优雅关停。
pub(crate) struct MetricsServer {
    /// 实际监听地址（`:0` 测试时才知道真实端口）。
    addr: SocketAddr,
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

impl MetricsServer {
    /// 绑定并启动。**先 bind**，失败立刻返回错误。
    pub(crate) fn spawn(
        addr: SocketAddr,
        registry: Registry,
        process: Option<Arc<ProcessMetrics>>,
    ) -> Result<Self, TelemetryError> {
        let listener = std::net::TcpListener::bind(addr)
            .map_err(|source| TelemetryError::Bind { addr, source })?;
        // 真实端口（`:0` 的场景）。
        let local_addr = listener.local_addr().unwrap_or(addr);
        listener.set_nonblocking(true)?;

        let state = MetricsState { registry, process };
        let app = Router::new()
            .route("/metrics", get(metrics))
            .with_state(state);
        let (stop_tx, stop_rx) = oneshot::channel();

        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(serve(listener, app, stop_rx));
            }
            Err(_) => {
                // 没有运行时（sync main / 单测）：起一个专用线程跑 current-thread runtime。
                std::thread::Builder::new()
                    .name("roostbot-metrics".to_owned())
                    .spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build();
                        match runtime {
                            Ok(runtime) => runtime.block_on(serve(listener, app, stop_rx)),
                            Err(err) => tracing::warn!(error = %err, "指标监听线程启动失败"),
                        }
                    })
                    .map_err(TelemetryError::Io)?;
            }
        }

        Ok(Self {
            addr: local_addr,
            stop: Mutex::new(Some(stop_tx)),
        })
    }

    /// 实际监听地址（测试 / 启动日志用）。
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 优雅关停（幂等）。
    pub(crate) fn stop(&self) {
        if let Ok(mut stop) = self.stop.lock() {
            drop(stop.take());
        }
    }
}

impl Drop for MetricsServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 真正跑 axum 的 future。
async fn serve(listener: std::net::TcpListener, app: Router, stop: oneshot::Receiver<()>) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(error = %err, "指标监听器注册失败");
            return;
        }
    };
    if let Err(err) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = stop.await;
        })
        .await
    {
        tracing::warn!(error = %err, "指标服务器异常退出");
    }
}

/// `GET /metrics`：应用指标 + 进程指标。
async fn metrics(State(state): State<MetricsState>) -> Response {
    let mut body = String::new();

    // 应用指标（OTel → prometheus registry）。
    let families = state.registry.gather();
    let mut buffer = Vec::new();
    if let Err(err) = TextEncoder::new().encode(&families, &mut buffer) {
        tracing::warn!(error = %err, "编码应用指标失败");
    }
    if let Ok(text) = String::from_utf8(buffer) {
        body.push_str(&text);
    }

    // 进程指标（metrics facade → metrics-exporter-prometheus）。
    if let Some(process) = &state.process {
        process.collect();
        let process_text = process.render();
        if !process_text.is_empty() {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&process_text);
        }
    }

    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// 起在 `:0` 上，抓一次 `/metrics`，确认文本端点可用且带 EOF 边界。
    #[tokio::test]
    async fn metrics_endpoint_serves_prometheus_text() {
        let registry = Registry::new();
        let counter =
            prometheus::IntCounter::with_opts(prometheus::Opts::new("test_metric_total", "test"))
                .expect("counter");
        counter.inc();
        registry
            .register(Box::new(counter.clone()))
            .expect("register");

        let server = MetricsServer::spawn("127.0.0.1:0".parse().expect("addr"), registry, None)
            .expect("启动指标服务器");
        let addr = server.addr();

        let body = http_get(addr, "/metrics").await;
        assert!(body.contains("test_metric_total 1"), "{body}");
        assert!(body.contains("text/plain"), "响应头应声明文本格式");
    }

    /// 没装 recorder 时 `/metrics` 仍然有应用指标（进程指标缺席不报错）。
    #[tokio::test]
    async fn process_metrics_are_optional() {
        let registry = Registry::new();
        let server = MetricsServer::spawn("127.0.0.1:0".parse().expect("addr"), registry, None)
            .expect("启动指标服务器");
        let body = http_get(server.addr(), "/metrics").await;
        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(!body.contains("process_resident_memory_bytes"));
    }

    /// 极简 HTTP/1.1 GET：避免为了一个测试引入 HTTP 客户端依赖。
    async fn http_get(addr: SocketAddr, path: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("连接指标端口");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("写请求");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("读响应");
        response
    }
}

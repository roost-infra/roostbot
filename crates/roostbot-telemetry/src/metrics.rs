//! 指标记录面：**所有指标名与 label 都按 `docs/design/observability.md` 的目录**。
//!
//! # 为什么是"句柄"而不是全局单例
//!
//! [`Telemetry`] 是 `Clone` 的轻量句柄，由 `AppState` 持有并传给需要打点的地方
//! （HTTP 中间件、回合、writer、worker、采样循环）。未配置时它是
//! [`Telemetry::disabled`]——内部是 `None`，每次打点只是一次 `Option` 判断，
//! **不创建 instrument、不碰全局状态**，所以测试完全不需要 collector。
//!
//! # label 基数红线
//!
//! - `route` 用**模板**（`/api/v1/threads/{thread_id}`），绝不出现真实 id；
//! - `run_id` / `thread_id` / `user_id` **不进任何 label**；按 run 定位请查日志或 trace；
//! - 其余 label 都是有限集合：method / status / source / outcome / kind / state /
//!   provider / model（目录里的 key，不是用户输入）。
//!
//! # 直方图桶
//!
//! 延迟统一用 [`LATENCY_BUCKETS`]（秒，5ms → 60s）。模型调用与回合可能超过 60s，
//! 用 [`LONG_BUCKETS`]（追加 120s / 300s）；落库批量很小，用
//! [`PERSIST_BUCKETS`]（1ms → 10s），否则 p99 全落在第一个桶里没有诊断价值。

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter, UpDownCounter};
use opentelemetry::{KeyValue, Value};

/// 通用延迟桶（秒）：`observability.md` §0 的固定口径。
pub const LATENCY_BUCKETS: [f64; 13] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

/// 长耗时（模型 / 整个回合）：在通用桶之后补 120s / 300s。
pub const LONG_BUCKETS: [f64; 15] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

/// 增量间隔（秒）：SSE 场景的常态是 10ms ~ 1s，长尾到 10s。
pub const GAP_BUCKETS: [f64; 13] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// 落库批量（毫秒级事务）：1ms → 10s。
pub const PERSIST_BUCKETS: [f64; 12] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0,
];

/// 一次 append 的批大小（item 条数）。
pub const BATCH_BUCKETS: [f64; 8] = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0];

/// 回合的来源（`runs_started_total{source}`）。
///
/// 只允许这四个值：API 的 `/threads/{id}/messages`、房间、自动化触发。
/// 子代理回合走线程路径，记成 `thread`（它不是用户可见的独立来源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunSource {
    /// 线程回合（`POST /threads/{id}/messages`、定时唤醒、子代理）。
    Thread,
    /// 房间回合（`POST /rooms/{id}/messages`）。
    Room,
    /// 私信回合同样走线程起跑；预留给 DSH 式私信入口。
    Dm,
    /// 自动化触发（worker 的 `automation_fire`）。
    Automation,
    /// 审批续跑（`POST /v1/approvals/{id}/answer` 起的新回合）。
    ///
    /// 它不是用户发的新消息：`prompt = None`，历史里只有
    /// `assistant(tool_calls)` + `tool(tool_result)`。单独记一个 label 是为了让
    /// "用户发消息" 与 "审批把人叫回来" 在 `runs_started_total` 里可区分。
    Approval,
}

impl RunSource {
    /// label 取值（固定字符串，不做 `format!`）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Room => "room",
            Self::Dm => "dm",
            Self::Automation => "automation",
            Self::Approval => "approval",
        }
    }
}

/// 指标句柄。`inner == None` = 未配置（no-op）。
#[derive(Debug, Clone, Default)]
pub struct Telemetry {
    inner: Option<Arc<Instruments>>,
}

impl Telemetry {
    /// 未配置的句柄：所有打点都是 no-op。
    #[must_use]
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// 用真实 meter 建句柄（只在 `init` 里调用；测试也用它验证输出）。
    #[must_use]
    pub fn from_meter(meter: &Meter) -> Self {
        Self {
            inner: Some(Arc::new(Instruments::new(meter))),
        }
    }

    /// 是否已装 exporter（`false` 时所有方法是 no-op）。
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.inner.is_some()
    }

    // ---- HTTP（RED） ----

    /// `http_requests_total{route, method, status}`。
    pub fn http_request(&self, route: &str, method: &str, status: u16) {
        if let Some(inner) = &self.inner {
            inner.http_requests.add(
                1,
                &[
                    kv("route", route),
                    kv("method", method),
                    kv("status", &status.to_string()),
                ],
            );
        }
    }

    /// `http_request_duration_seconds{route, method}`。**SSE 不记**（见 [`crate::sse`]）。
    pub fn http_request_duration(&self, route: &str, method: &str, seconds: f64) {
        if let Some(inner) = &self.inner {
            inner.http_request_duration.record(
                seconds.max(0.0),
                &[kv("route", route), kv("method", method)],
            );
        }
    }

    /// `http_requests_in_flight{route}` +1。
    pub fn http_in_flight_inc(&self, route: &str) {
        if let Some(inner) = &self.inner {
            inner.http_requests_in_flight.add(1, &[kv("route", route)]);
        }
    }

    /// `http_requests_in_flight{route}` -1。
    pub fn http_in_flight_dec(&self, route: &str) {
        if let Some(inner) = &self.inner {
            inner.http_requests_in_flight.add(-1, &[kv("route", route)]);
        }
    }

    /// `http_response_bytes_total{route}`。
    pub fn http_response_bytes(&self, route: &str, bytes: u64) {
        if let Some(inner) = &self.inner {
            inner.http_response_bytes.add(bytes, &[kv("route", route)]);
        }
    }

    // ---- SSE ----

    /// `sse_connections{stream}` +1（连接建立 / 订阅成功）。
    pub fn sse_connection_inc(&self, stream: &str) {
        if let Some(inner) = &self.inner {
            inner.sse_connections.add(1, &[kv("stream", stream)]);
        }
    }

    /// `sse_connections{stream}` -1（流结束或被丢弃）。
    pub fn sse_connection_dec(&self, stream: &str) {
        if let Some(inner) = &self.inner {
            inner.sse_connections.add(-1, &[kv("stream", stream)]);
        }
    }

    /// `sse_connection_seconds{stream}`：一条连接的存活时长。
    pub fn sse_connection_seconds(&self, stream: &str, seconds: f64) {
        if let Some(inner) = &self.inner {
            inner
                .sse_connection_seconds
                .record(seconds.max(0.0), &[kv("stream", stream)]);
        }
    }

    /// `sse_slow_consumers_total{stream}`：广播通道 `Lagged` 次数。
    pub fn sse_slow_consumer(&self, stream: &str) {
        if let Some(inner) = &self.inner {
            inner.sse_slow_consumers.add(1, &[kv("stream", stream)]);
        }
    }

    /// `sse_disconnects_total{reason}`：`turn_completed` / `channel_closed` /
    /// `client_closed`。
    pub fn sse_disconnect(&self, reason: &str) {
        if let Some(inner) = &self.inner {
            inner.sse_disconnects.add(1, &[kv("reason", reason)]);
        }
    }

    // ---- 回合 ----

    /// `runs_started_total{source}`。
    pub fn run_started(&self, source: RunSource) {
        if let Some(inner) = &self.inner {
            inner.runs_started.add(1, &[kv("source", source.as_str())]);
        }
    }

    /// `runs_running` +1（起跑）。
    pub fn run_running_inc(&self) {
        if let Some(inner) = &self.inner {
            inner.runs_running.add(1, &[]);
        }
    }

    /// `runs_running` -1（终态落库后）。
    pub fn run_running_dec(&self) {
        if let Some(inner) = &self.inner {
            inner.runs_running.add(-1, &[]);
        }
    }

    /// `runs_finished_total{status}` + `turn_duration_seconds{status}`。
    pub fn run_finished(&self, status: &str, seconds: f64) {
        if let Some(inner) = &self.inner {
            let attrs = [kv("status", status)];
            inner.runs_finished.add(1, &attrs);
            inner.turn_duration.record(seconds.max(0.0), &attrs);
        }
    }

    /// `approvals_pending`（定时采样）。
    pub fn set_approvals_pending(&self, value: u64) {
        if let Some(inner) = &self.inner {
            inner.approvals_pending.record(value, &[]);
        }
    }

    /// `inbox_pending{kind}`（定时采样；`kind=steer|queue`）。
    pub fn set_inbox_pending(&self, kind: &str, value: u64) {
        if let Some(inner) = &self.inner {
            inner.inbox_pending.record(value, &[kv("kind", kind)]);
        }
    }

    // ---- 模型 ----

    /// `model_calls_total{provider, model, outcome}`；`outcome` 为 `ok|error`。
    pub fn model_call(&self, provider: &str, model: &str, outcome: &str) {
        if let Some(inner) = &self.inner {
            inner.model_calls.add(
                1,
                &[
                    kv("provider", provider),
                    kv("model", model),
                    kv("outcome", outcome),
                ],
            );
        }
    }

    /// `model_duration_seconds{model, kind=complete|stream}`。
    pub fn model_duration(&self, model: &str, kind: &str, seconds: f64) {
        if let Some(inner) = &self.inner {
            inner
                .model_duration
                .record(seconds.max(0.0), &[kv("model", model), kv("kind", kind)]);
        }
    }

    /// `model_ttft_seconds{model}`（回合内首个正文增量的延迟）。
    pub fn model_ttft(&self, model: &str, seconds: f64) {
        if let Some(inner) = &self.inner {
            inner
                .model_ttft
                .record(seconds.max(0.0), &[kv("model", model)]);
        }
    }

    /// `model_chunk_gap_seconds{model}`：一回合记 p50 与 p95 两个观测（见模块文档）。
    pub fn model_chunk_gap(&self, model: &str, seconds: f64) {
        if let Some(inner) = &self.inner {
            inner
                .model_chunk_gap
                .record(seconds.max(0.0), &[kv("model", model)]);
        }
    }

    /// `model_tokens_total{model, kind=input|output|cache_read}`。
    pub fn model_tokens(&self, model: &str, kind: &str, tokens: u64) {
        if let Some(inner) = &self.inner {
            if tokens == 0 {
                return;
            }
            inner
                .model_tokens
                .add(tokens, &[kv("model", model), kv("kind", kind)]);
        }
    }

    // ---- 存储 ----

    /// `db_pool_connections{state=idle|used}`（定时采样）。
    pub fn set_db_pool_connections(&self, state: &str, value: u64) {
        if let Some(inner) = &self.inner {
            inner
                .db_pool_connections
                .record(value, &[kv("state", state)]);
        }
    }

    /// `db_pool_max_connections`（启动 / 采样时读 `pool.options()`）。
    pub fn set_db_pool_max_connections(&self, value: u64) {
        if let Some(inner) = &self.inner {
            inner.db_pool_max_connections.record(value, &[]);
        }
    }

    /// `items_persist_batch_size`（一次批量 append 的 item 条数）。
    pub fn items_persist_batch_size(&self, items: usize) {
        if let Some(inner) = &self.inner {
            inner
                .items_persist_batch_size
                .record(u64::try_from(items).unwrap_or(u64::MAX), &[]);
        }
    }

    /// `items_persist_duration_seconds`（一次批量 append 的墙钟）。
    pub fn items_persist_duration(&self, seconds: f64) {
        if let Some(inner) = &self.inner {
            inner.items_persist_duration.record(seconds.max(0.0), &[]);
        }
    }

    /// `items_persist_failures_total`。
    pub fn items_persist_failure(&self) {
        if let Some(inner) = &self.inner {
            inner.items_persist_failures.add(1, &[]);
        }
    }

    // ---- 队列 / worker ----

    /// `worker_slots_active` +1（worker 领取任务前）。
    pub fn worker_slot_inc(&self) {
        if let Some(inner) = &self.inner {
            inner.worker_slots_active.add(1, &[]);
        }
    }

    /// `worker_slots_active` -1（任务结束 / 出错退避前）。
    pub fn worker_slot_dec(&self) {
        if let Some(inner) = &self.inner {
            inner.worker_slots_active.add(-1, &[]);
        }
    }

    /// `jobs_running` / `jobs_queued` / `jobs_dead`（定时 SQL 采样，DB 是权威）。
    pub fn set_jobs(&self, running: u64, queued: u64, dead: u64) {
        if let Some(inner) = &self.inner {
            inner.jobs_running.record(running, &[]);
            inner.jobs_queued.record(queued, &[]);
            inner.jobs_dead.record(dead, &[]);
        }
    }
}

/// 造一个字符串 label（`KeyValue::new` 接受 `&str` 时不会申请 String，
/// 但 `Value` 在导出时才序列化，所以这里直接用 `&str` 是安全的）。
fn kv(key: &'static str, value: &str) -> KeyValue {
    KeyValue::new(key, Value::from(value.to_owned()))
}

/// 全部 instrument 的持有者：**只在 `init` / 测试里创建一次**。
///
/// instrument 一旦创建就绑定到创建时的 meter provider；所以必须先 `init`
/// 再构造 `AppState`，否则句柄会永远指向 no-op meter（这条纪律写在 `init` 文档里）。
#[derive(Debug)]
struct Instruments {
    http_requests: Counter<u64>,
    http_request_duration: Histogram<f64>,
    http_requests_in_flight: UpDownCounter<i64>,
    http_response_bytes: Counter<u64>,
    sse_connections: UpDownCounter<i64>,
    sse_connection_seconds: Histogram<f64>,
    sse_slow_consumers: Counter<u64>,
    sse_disconnects: Counter<u64>,
    runs_started: Counter<u64>,
    runs_running: UpDownCounter<i64>,
    runs_finished: Counter<u64>,
    turn_duration: Histogram<f64>,
    approvals_pending: Gauge<u64>,
    inbox_pending: Gauge<u64>,
    model_calls: Counter<u64>,
    model_duration: Histogram<f64>,
    model_ttft: Histogram<f64>,
    model_chunk_gap: Histogram<f64>,
    model_tokens: Counter<u64>,
    db_pool_connections: Gauge<u64>,
    db_pool_max_connections: Gauge<u64>,
    items_persist_batch_size: Histogram<u64>,
    items_persist_duration: Histogram<f64>,
    items_persist_failures: Counter<u64>,
    worker_slots_active: UpDownCounter<i64>,
    jobs_running: Gauge<u64>,
    jobs_queued: Gauge<u64>,
    jobs_dead: Gauge<u64>,
}

impl Instruments {
    fn new(meter: &Meter) -> Self {
        let latency = LATENCY_BUCKETS.to_vec();
        let long = LONG_BUCKETS.to_vec();
        let persist = PERSIST_BUCKETS.to_vec();
        let batch = BATCH_BUCKETS.to_vec();
        Self {
            http_requests: meter
                .u64_counter("http_requests_total")
                .with_description("HTTP 请求数（route 是模板，不是真实 id）")
                .build(),
            http_request_duration: meter
                .f64_histogram("http_request_duration_seconds")
                .with_description("HTTP 请求耗时（不含 SSE 长连接）")
                .with_boundaries(latency.clone())
                .build(),
            http_requests_in_flight: meter
                .i64_up_down_counter("http_requests_in_flight")
                .with_description(
                    "在飞 HTTP 请求处理数（SSE 在写完响应头即结束，连接数看 sse_connections）",
                )
                .build(),
            http_response_bytes: meter
                .u64_counter("http_response_bytes_total")
                .with_description("HTTP 响应字节数")
                .build(),
            sse_connections: meter
                .i64_up_down_counter("sse_connections")
                .with_description("当前 SSE 连接数")
                .build(),
            sse_connection_seconds: meter
                .f64_histogram("sse_connection_seconds")
                .with_description("SSE 连接存活时长")
                .with_boundaries(long.clone())
                .build(),
            sse_slow_consumers: meter
                .u64_counter("sse_slow_consumers_total")
                .with_description("SSE 订阅者落后（broadcast Lagged）次数")
                .build(),
            sse_disconnects: meter
                .u64_counter("sse_disconnects_total")
                .with_description("SSE 断开原因计数")
                .build(),
            runs_started: meter
                .u64_counter("runs_started_total")
                .with_description("回合起跑数")
                .build(),
            runs_running: meter
                .i64_up_down_counter("runs_running")
                .with_description("当前在跑回合数")
                .build(),
            runs_finished: meter
                .u64_counter("runs_finished_total")
                .with_description("回合终态数")
                .build(),
            turn_duration: meter
                .f64_histogram("turn_duration_seconds")
                .with_description("回合墙钟（起跑到终态落库）")
                .with_boundaries(long.clone())
                .build(),
            approvals_pending: meter
                .u64_gauge("approvals_pending")
                .with_description("待决审批数")
                .build(),
            inbox_pending: meter
                .u64_gauge("inbox_pending")
                .with_description("收件箱待消费消息数")
                .build(),
            model_calls: meter
                .u64_counter("model_calls_total")
                .with_description("模型调用次数")
                .build(),
            model_duration: meter
                .f64_histogram("model_duration_seconds")
                .with_description("单次模型调用耗时")
                .with_boundaries(long.clone())
                .build(),
            model_ttft: meter
                .f64_histogram("model_ttft_seconds")
                .with_description("首正文增量延迟")
                .with_boundaries(long.clone())
                .build(),
            model_chunk_gap: meter
                .f64_histogram("model_chunk_gap_seconds")
                .with_description("相邻增量间隔（每回合 p50/p95 各一个观测）")
                .with_boundaries(GAP_BUCKETS.to_vec())
                .build(),
            model_tokens: meter
                .u64_counter("model_tokens_total")
                .with_description("模型 token 用量（input/output/cache_read）")
                .build(),
            db_pool_connections: meter
                .u64_gauge("db_pool_connections")
                .with_description("连接池连接数（idle/used）")
                .build(),
            db_pool_max_connections: meter
                .u64_gauge("db_pool_max_connections")
                .with_description("连接池上限")
                .build(),
            items_persist_batch_size: meter
                .u64_histogram("items_persist_batch_size")
                .with_description("一次批量落库的 item 条数")
                .with_boundaries(batch)
                .build(),
            items_persist_duration: meter
                .f64_histogram("items_persist_duration_seconds")
                .with_description("一次批量落库耗时")
                .with_boundaries(persist)
                .build(),
            items_persist_failures: meter
                .u64_counter("items_persist_failures_total")
                .with_description("批量落库失败次数")
                .build(),
            worker_slots_active: meter
                .i64_up_down_counter("worker_slots_active")
                .with_description("worker 并发槽位占用")
                .build(),
            jobs_running: meter
                .u64_gauge("jobs_running")
                .with_description("DB 中 running 的 job 数")
                .build(),
            jobs_queued: meter
                .u64_gauge("jobs_queued")
                .with_description("DB 中 queued 的 job 数")
                .build(),
            jobs_dead: meter
                .u64_gauge("jobs_dead")
                .with_description("DB 中 dead 的 job 数")
                .build(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use prometheus::Encoder;

    use super::*;

    /// 测试用 Telemetry：真实 OTel meter → Prometheus exporter → 独立 registry。
    ///
    /// 返回 provider 是为了把它保活（instrument 的生命周期挂在 pipeline 上）。
    pub(crate) fn test_telemetry() -> (Telemetry, prometheus::Registry, SdkMeterProvider) {
        let registry = prometheus::Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .without_units()
            .without_counter_suffixes()
            .scope_info_enabled(false)
            .without_target_info()
            .build()
            .expect("prometheus exporter 构造");
        let provider = SdkMeterProvider::builder().with_reader(exporter).build();
        let meter = provider.meter("roostbot-test");
        (Telemetry::from_meter(&meter), registry, provider)
    }

    /// 把 registry 渲染成 Prometheus 文本（与 `/metrics` 同一编码器）。
    pub(crate) fn render(registry: &prometheus::Registry) -> String {
        let mut buffer = Vec::new();
        prometheus::TextEncoder::new()
            .encode(&registry.gather(), &mut buffer)
            .expect("编码");
        String::from_utf8(buffer).expect("UTF-8")
    }

    #[test]
    fn disabled_handle_is_a_noop() {
        let telemetry = Telemetry::disabled();
        assert!(!telemetry.enabled());
        // 任何打点都不应 panic（也没有 collector 可查）。
        telemetry.http_request("/x", "GET", 200);
        telemetry.http_request_duration("/x", "GET", 0.1);
        telemetry.http_in_flight_inc("/x");
        telemetry.http_in_flight_dec("/x");
        telemetry.sse_connection_inc("threads");
        telemetry.sse_connection_dec("threads");
        telemetry.run_started(RunSource::Thread);
        telemetry.run_running_inc();
        telemetry.run_running_dec();
        telemetry.run_finished("completed", 1.0);
        telemetry.model_call("p", "m", "ok");
        telemetry.model_tokens("m", "input", 10);
        telemetry.worker_slot_inc();
        telemetry.worker_slot_dec();
    }

    #[test]
    fn http_metrics_keep_route_method_and_status_labels() {
        let (telemetry, registry, _provider) = test_telemetry();
        telemetry.http_request("/api/v1/threads/{thread_id}", "GET", 200);
        telemetry.http_request_duration("/api/v1/threads/{thread_id}", "GET", 0.123);
        telemetry.http_response_bytes("/api/v1/threads/{thread_id}", 42);
        let text = render(&registry);
        assert!(
            text.contains(
                "http_requests_total{method=\"GET\",route=\"/api/v1/threads/{thread_id}\",status=\"200\"} 1"
            ),
            "{text}"
        );
        assert!(
            text.contains("http_request_duration_seconds_sum{method=\"GET\",route=\"/api/v1/threads/{thread_id}\"}"),
            "{text}"
        );
        assert!(
            text.contains("http_response_bytes_total{route=\"/api/v1/threads/{thread_id}\"} 42"),
            "{text}"
        );
    }

    #[test]
    fn sse_gauges_count_up_and_down() {
        let (telemetry, registry, _provider) = test_telemetry();
        telemetry.sse_connection_inc("threads");
        telemetry.sse_connection_inc("threads");
        telemetry.sse_slow_consumer("threads");
        telemetry.sse_disconnect("turn_completed");
        telemetry.sse_connection_seconds("threads", 3.5);
        let text = render(&registry);
        assert!(
            text.contains("sse_connections{stream=\"threads\"} 2"),
            "{text}"
        );
        assert!(
            text.contains("sse_slow_consumers_total{stream=\"threads\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("sse_disconnects_total{reason=\"turn_completed\"} 1"),
            "{text}"
        );

        telemetry.sse_connection_dec("threads");
        telemetry.sse_connection_dec("threads");
        let text = render(&registry);
        assert!(
            text.contains("sse_connections{stream=\"threads\"} 0"),
            "{text}"
        );
    }

    #[test]
    fn run_and_model_metrics_use_low_cardinality_labels() {
        let (telemetry, registry, _provider) = test_telemetry();
        telemetry.run_started(RunSource::Automation);
        // 审批续跑是**独立**的来源：用户没发消息，是"把人叫回来"。
        telemetry.run_started(RunSource::Approval);
        telemetry.run_running_inc();
        telemetry.run_finished("failed", 12.5);
        telemetry.model_call("openai", "gpt-5", "ok");
        telemetry.model_duration("gpt-5", "stream", 2.0);
        telemetry.model_ttft("gpt-5", 0.4);
        telemetry.model_chunk_gap("gpt-5", 0.02);
        telemetry.model_tokens("gpt-5", "cache_read", 128);
        let text = render(&registry);
        assert!(
            text.contains("runs_started_total{source=\"automation\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("runs_started_total{source=\"approval\"} 1"),
            "审批续跑必须有自己的 source label：{text}"
        );
        assert!(text.contains("runs_running 1"), "{text}");
        assert!(
            text.contains("runs_finished_total{status=\"failed\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("turn_duration_seconds_count{status=\"failed\"} 1"),
            "{text}"
        );
        assert!(
            text.contains(
                "model_calls_total{model=\"gpt-5\",outcome=\"ok\",provider=\"openai\"} 1"
            ),
            "{text}"
        );
        assert!(
            text.contains("model_ttft_seconds_count{model=\"gpt-5\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("model_tokens_total{kind=\"cache_read\",model=\"gpt-5\"} 128"),
            "{text}"
        );
        // 基数红线：任何文本里都不应出现 run_id / thread_id 这种 label。
        for leaked in ["run_id", "thread_id=", "user_id"] {
            assert!(!text.contains(leaked), "指标里不该出现 {leaked}: {text}");
        }
    }

    #[test]
    fn storage_and_queue_gauges_are_set_absolutely() {
        let (telemetry, registry, _provider) = test_telemetry();
        telemetry.set_db_pool_connections("idle", 3);
        telemetry.set_db_pool_connections("used", 1);
        telemetry.set_db_pool_max_connections(10);
        telemetry.items_persist_batch_size(7);
        telemetry.items_persist_duration(0.004);
        telemetry.items_persist_failure();
        telemetry.worker_slot_inc();
        telemetry.set_jobs(2, 5, 1);
        let text = render(&registry);
        assert!(
            text.contains("db_pool_connections{state=\"idle\"} 3"),
            "{text}"
        );
        assert!(
            text.contains("db_pool_connections{state=\"used\"} 1"),
            "{text}"
        );
        assert!(text.contains("db_pool_max_connections 10"), "{text}");
        assert!(text.contains("items_persist_batch_size_count 1"), "{text}");
        assert!(text.contains("items_persist_failures_total 1"), "{text}");
        assert!(text.contains("worker_slots_active 1"), "{text}");
        assert!(text.contains("jobs_running 2"), "{text}");
        assert!(text.contains("jobs_queued 5"), "{text}");
        assert!(text.contains("jobs_dead 1"), "{text}");
    }

    /// 零 token 不产生时间序列（避免 `0` 的稀疏序列污染缓存命中率查询）。
    #[test]
    fn zero_tokens_are_not_recorded() {
        let (telemetry, registry, _provider) = test_telemetry();
        telemetry.model_tokens("m", "input", 0);
        telemetry.model_tokens("m", "output", 5);
        let text = render(&registry);
        assert!(!text.contains("kind=\"input\""), "{text}");
        assert!(
            text.contains("model_tokens_total{kind=\"output\",model=\"m\"} 5"),
            "{text}"
        );
    }
}

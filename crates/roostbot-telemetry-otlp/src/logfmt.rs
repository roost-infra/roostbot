//! 日志 ↔ trace 对齐：stdout 的 JSON 日志顶层带 `trace_id` / `span_id`。
//!
//! # 为什么"包住"默认 formatter，而不是自己拼 JSON
//!
//! 现有 JSON 形状（`timestamp` / `level` / `fields` / `target` / `span` /
//! `spans`）已经被 Promtail/Loki 与人工排查依赖，见 `docs/design/observability.md`
//! §8。这里先用 `tracing-subscriber` 的默认 JSON formatter 渲染出**和原来逐字一致**
//! 的一行，再把两个顶层字段插在最前面：
//!
//! ```text
//! {"trace_id":"…","span_id":"…","timestamp":"…","level":"INFO",…}
//! ```
//!
//! 没有 span 上下文的事件不插任何键——形状与第一批完全一样。
//!
//! # id 从哪来（两条路径）
//!
//! 1. **装了 OTel 层**（`OTEL_EXPORTER_OTLP_ENDPOINT` 配置了）：
//!    按事件的父 span 读取它的 OpenTelemetry `SpanContext`，即使该 span 从未
//!    被 enter。日志里的 32 位 `trace_id` / 16 位 `span_id` 与导出 trace 一致。
//! 2. **没装 OTel 层**：由 [`TraceIdLayer`] 在 `on_new_span` 时给每个 span 生成
//!    后备 id 并写进 span extensions。子 span 继承父 span 的 `trace_id`，
//!    `span_id` 各自独立——所以同一请求里的日志仍然能按 trace 串起来。
//!    显式根 span（`parent: None`）不继承当前 trace_id。
//!    后备 id 用 `RandomState` 的随机 hash 生成（不引入 `rand`），只用于日志，
//!    不参与导出。
//!
//! `init_tracing` 通过 [`json_fmt_layer`] 的 `otel_spans` 参数选择对应分支。
//!
//! # 性能
//!
//! - span 外的事件：零额外分配，直接透传原 formatter；
//! - span 内的事件：先渲染到 `String` 再插入两个键，多一次行内分配。
//!   日志不是热点路径，正确性优先。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::dispatcher::WeakDispatch;
use tracing::{Dispatch, Event, Subscriber};
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, JsonFields, Writer};
use tracing_subscriber::fmt::{FmtContext, Layer as FmtLayer, MakeWriter};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// 未配置 OTel 时使用的日志关联 id。
#[derive(Debug, Clone, Copy)]
struct SpanIds {
    /// 32 位 hex 的 trace id（u128）。
    trace_id: u128,
    /// 16 位 hex 的 span id（u64）。
    span_id: u64,
}

/// 后备 id 的进程内计数器：同一纳秒内的多个 span 也不会撞。
static SPAN_NONCE: AtomicU64 = AtomicU64::new(1);

/// 给日志 formatter 提供后备 id，或提供查找 OTel span 的 dispatch。
pub(crate) enum TraceIdLayer {
    Local,
    Otel(OnceLock<WeakDispatch>),
}

impl<S> Layer<S> for TraceIdLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_register_dispatch(&self, dispatch: &Dispatch) {
        if let Self::Otel(slot) = self {
            slot.get_or_init(|| dispatch.downgrade());
        }
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        if let Some(span) = ctx.span(id) {
            match self {
                Self::Local => {
                    let trace_id = parent_trace_id(attrs, &ctx).unwrap_or_else(new_trace_id);
                    let span_id = new_span_id();
                    span.extensions_mut().insert(SpanIds { trace_id, span_id });
                }
                Self::Otel(dispatch) => {
                    if let Some(dispatch) = dispatch.get() {
                        span.extensions_mut().insert(dispatch.clone());
                    }
                }
            }
        }
    }
}

/// 子 span 继承父 span 的 trace id；显式根 span 没有父 span。
fn parent_trace_id<S>(attrs: &tracing::span::Attributes<'_>, ctx: &Context<'_, S>) -> Option<u128>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let parent = if let Some(id) = attrs.parent() {
        ctx.span(id)
    } else if attrs.is_contextual() {
        ctx.lookup_current()
    } else {
        None
    }?;
    let extensions = parent.extensions();
    extensions.get::<SpanIds>().map(|ids| ids.trace_id)
}

/// 随机 trace id（128 位，非零）。
///
/// 用 `RandomState` 的随机 hash 而不是 `rand`：id 只需要不重复，不需要密码学强度。
fn new_trace_id() -> u128 {
    let high = random_u64(0x9e37_79b9_7f4a_7c15);
    let low = random_u64(0xc2b2_ae3d_27d4_eb4f);
    let id = (u128::from(high) << 64) | u128::from(low);
    if id == 0 { 1 } else { id }
}

/// 随机 span id（64 位，非零）。
fn new_span_id() -> u64 {
    let id = random_u64(0x1656_67b1_9e37_79f9);
    if id == 0 { 1 } else { id }
}

/// 一次随机 64 位：随机 hasher 种子 + 单调计数器 + 墙钟纳秒，三者一起打散。
fn random_u64(salt: u64) -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(salt);
    hasher.write_u64(SPAN_NONCE.fetch_add(1, Ordering::Relaxed));
    if let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.write_u128(now.as_nanos());
    }
    hasher.finish()
}

/// 日志里要注入的两个 id。对外只有字符串形式（hex）。
#[derive(Debug)]
struct CorrelationIds {
    trace_id: String,
    span_id: String,
}

/// 包住默认 JSON formatter，给事件补 `trace_id` / `span_id`。
///
/// 字段形状由内层 `tracing_subscriber::fmt::format::json()` 保证；本类型只负责
/// 在行首插入两个键（见模块文档）。
#[derive(Debug)]
pub(crate) struct CorrelatedJson {
    inner: tracing_subscriber::fmt::format::Format<
        tracing_subscriber::fmt::format::Json,
        tracing_subscriber::fmt::time::SystemTime,
    >,
    /// `true` = 装了 OTel 层，id 取自 OpenTelemetry span context。
    otel_spans: bool,
}

impl CorrelatedJson {
    fn new(otel_spans: bool) -> Self {
        Self {
            inner: tracing_subscriber::fmt::format::json(),
            otel_spans,
        }
    }
}

impl<S, N> FormatEvent<S, N> for CorrelatedJson
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let Some(ids) = correlation_ids(ctx, self.otel_spans) else {
            // 无 span 上下文：与第一批完全一样，零额外分配。
            return self.inner.format_event(ctx, writer, event);
        };
        let mut line = String::new();
        self.inner
            .format_event(ctx, Writer::new(&mut line), event)?;
        match inject_ids(&line, &ids) {
            Some(correlated) => writer.write_str(&correlated),
            // 理论上不会发生（内层一定输出 JSON 对象）；发生了也要原样输出，不丢日志。
            None => writer.write_str(&line),
        }
    }
}

/// 取当前事件的关联 id：先 OTel span context（配置了 trace 导出时），
/// 再后备的 [`SpanIds`]（未配置时）。
fn correlation_ids<S, N>(ctx: &FmtContext<'_, S, N>, otel_spans: bool) -> Option<CorrelationIds>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    // 没有 span 上下文（含"span 已关闭"）就不注 id。
    let span = ctx.parent_span()?;
    if otel_spans {
        // Use the registered dispatch: formatting runs inside tracing's dispatch callback.
        let dispatch = span.extensions().get::<WeakDispatch>()?.upgrade()?;
        return otel_span_ids(&span.id(), &dispatch);
    }
    let extensions = span.extensions();
    let ids = extensions.get::<SpanIds>()?;
    Some(CorrelationIds {
        trace_id: format!("{:032x}", ids.trace_id),
        span_id: format!("{:016x}", ids.span_id),
    })
}

/// 从事件父 span 的 OpenTelemetry 上下文取 id。
fn otel_span_ids(id: &tracing::span::Id, dispatch: &Dispatch) -> Option<CorrelationIds> {
    use opentelemetry::trace::TraceContextExt as _;

    let context = tracing_opentelemetry::get_otel_context(id, dispatch)?;
    let span = context.span();
    let span_context = span.span_context();
    if span_context.is_valid() {
        Some(CorrelationIds {
            trace_id: span_context.trace_id().to_string(),
            span_id: span_context.span_id().to_string(),
        })
    } else {
        None
    }
}

/// 把两个顶层键插到一行 JSON 对象的最前面。
///
/// 内层 formatter 输出 `{...}\n`；这里把它变成 `{"trace_id":…,"span_id":…,...}\n`，
/// 其余字节不动（保持既有字段顺序与格式）。不是 `{` 开头就返回 `None`。
fn inject_ids(line: &str, ids: &CorrelationIds) -> Option<String> {
    let body = line.strip_prefix('{')?;
    Some(format!(
        "{{\"trace_id\":\"{}\",\"span_id\":\"{}\",{}",
        ids.trace_id, ids.span_id, body
    ))
}

/// 构造 stdio JSON 日志层：默认 JSON formatter + [`CorrelatedJson`] + 后备 id 层。
///
/// `otel_spans` 由 `init_tracing` 按 `guard.tracer().is_some()` 传入。
pub(crate) fn json_fmt_layer<S, W>(
    make_writer: W,
    otel_spans: bool,
) -> FmtLayer<S, JsonFields, CorrelatedJson, W>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'a> MakeWriter<'a> + 'static,
{
    tracing_subscriber::fmt::layer::<S>()
        .with_writer(make_writer)
        .json()
        .event_format(CorrelatedJson::new(otel_spans))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    /// 把日志写进内存，供测试断言（一行一条）。
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("capture 锁").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Capture {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// 每行都是一个 JSON 对象（顺带验证日志格式合法）。
    fn lines(capture: &Capture) -> Vec<serde_json::Value> {
        let bytes = capture.0.lock().expect("capture 锁").clone();
        String::from_utf8(bytes)
            .expect("日志应是 UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("每行都是合法 JSON"))
            .collect()
    }

    /// 无 OTel 层：后备 id 层 + 相关 formatter。
    fn plain_subscriber(capture: Capture) -> impl Subscriber + Send + Sync {
        tracing_subscriber::registry()
            .with(json_fmt_layer(capture, false))
            .with(TraceIdLayer::Local)
    }

    #[test]
    fn events_outside_spans_keep_the_original_shape() {
        let capture = Capture::default();
        let subscriber = plain_subscriber(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(answer = 42, "没有 span 的事件");
        });
        let events = lines(&capture);
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert!(event.get("trace_id").is_none(), "{event}");
        assert!(event.get("span_id").is_none(), "{event}");
        assert_eq!(event["level"], "INFO");
        assert_eq!(event["fields"]["message"], "没有 span 的事件");
        assert_eq!(event["fields"]["answer"], 42);
        assert!(event.get("timestamp").is_some(), "{event}");
        assert!(event.get("target").is_some(), "{event}");
    }

    #[test]
    fn span_events_carry_ids_without_otel_layer() {
        let capture = Capture::default();
        let subscriber = plain_subscriber(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let outer = tracing::info_span!("outer");
            let _outer_guard = outer.enter();
            tracing::info!(depth = 1, "外层事件");
            let inner = tracing::info_span!("inner");
            let _inner_guard = inner.enter();
            tracing::info!(depth = 2, "内层事件");
        });
        let events = lines(&capture);
        assert_eq!(events.len(), 2, "{events:?}");

        let outer_trace = events[0]["trace_id"].as_str().expect("外层 trace_id");
        let outer_span = events[0]["span_id"].as_str().expect("外层 span_id");
        let inner_trace = events[1]["trace_id"].as_str().expect("内层 trace_id");
        let inner_span = events[1]["span_id"].as_str().expect("内层 span_id");

        assert_eq!(
            outer_trace.len(),
            32,
            "trace_id 是 32 位 hex: {outer_trace}"
        );
        assert_eq!(outer_span.len(), 16, "span_id 是 16 位 hex: {outer_span}");
        assert!(
            outer_trace.chars().all(|c| c.is_ascii_hexdigit()),
            "trace_id 必须是 hex: {outer_trace}"
        );
        // 同一 trace 内 trace_id 相同，span_id 每层独立。
        assert_eq!(inner_trace, outer_trace, "子 span 继承 trace_id");
        assert_ne!(inner_span, outer_span, "每个 span 有自己的 span_id");
        // 原有字段仍在：保留 span / spans 结构。
        assert_eq!(events[0]["span"]["name"], "outer");
        assert_eq!(events[1]["span"]["name"], "inner");
        assert!(events[1]["spans"].is_array(), "{}", events[1]);
    }

    #[test]
    fn explicit_root_span_does_not_inherit_current_trace() {
        let capture = Capture::default();
        let subscriber = plain_subscriber(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let outer = tracing::info_span!("outer");
            let _outer_guard = outer.enter();
            tracing::info!("外层事件");
            let root = tracing::info_span!(parent: None, "root");
            let _root_guard = root.enter();
            tracing::info!("显式根 span 内的事件");
        });
        let events = lines(&capture);
        assert_eq!(events.len(), 2, "{events:?}");
        let outer_trace = events[0]["trace_id"].as_str().expect("外层 trace_id");
        let root_trace = events[1]["trace_id"].as_str().expect("根 span trace_id");
        assert_eq!(
            root_trace.len(),
            32,
            "显式根 span 仍有自己的 32 位 trace_id: {root_trace}"
        );
        assert_ne!(
            root_trace, outer_trace,
            "显式根 span 必须是独立 trace，不能继承外层 trace_id"
        );
    }

    /// 配置了 OTel 层时，日志里的 id 必须等于这个 span 的 OpenTelemetry span context——
    /// 也就是 exporter 会送去 Tempo 的那一份，所以两边能对上。
    #[test]
    fn logged_ids_match_the_otel_span_context() {
        use opentelemetry::trace::TraceContextExt as _;
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;

        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .build();
        let tracer = provider.tracer("roostbot-telemetry-test");
        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry()
            .with(json_fmt_layer(capture.clone(), true))
            .with(TraceIdLayer::Otel(OnceLock::new()))
            .with(tracing_opentelemetry::layer().with_tracer(tracer));

        let expected = tracing::subscriber::with_default(subscriber, || {
            let explicit_parent = tracing::info_span!("explicit_parent");
            tracing::info!(parent: &explicit_parent, "没有当前 span");
            let current = tracing::info_span!("current");
            let _guard = current.enter();
            tracing::info!(parent: &explicit_parent, "当前 span 不是事件父 span");
            tracing::info!("事件继承当前 span");

            [explicit_parent, current.clone()].map(|span| {
                let context = span.context();
                let span = context.span();
                let ids = span.span_context();
                assert!(ids.is_valid());
                (ids.trace_id().to_string(), ids.span_id().to_string())
            })
        });

        let events = lines(&capture);
        assert_eq!(events.len(), 3, "{events:?}");
        for (event, (trace_id, span_id)) in
            events
                .iter()
                .zip([&expected[0], &expected[0], &expected[1]])
        {
            assert_eq!(&event["trace_id"], trace_id, "{event}");
            assert_eq!(&event["span_id"], span_id, "{event}");
        }
    }

    /// `inject_ids` 只在以 `{` 开头时动行；异常输入原样放弃（不丢日志）。
    #[test]
    fn inject_ids_leaves_unexpected_lines_alone() {
        let ids = CorrelationIds {
            trace_id: "a".repeat(32),
            span_id: "b".repeat(16),
        };
        assert!(inject_ids("not json", &ids).is_none());
        let line = "{\"level\":\"INFO\"}\n";
        let injected = inject_ids(line, &ids).expect("以 { 开头");
        assert!(injected.starts_with("{\"trace_id\":\""));
        assert!(injected.ends_with("\"level\":\"INFO\"}\n"));
    }
}

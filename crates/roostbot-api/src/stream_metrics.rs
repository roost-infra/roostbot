//! 流式指标：**一个回合一条**，回答"为什么输出比模型慢"。
//!
//! 这一批只做**可测量**：进程内算一份 [`StreamMetrics`]、回合结束打**一条**结构化
//! 日志（`target: "roostbot::stream_metrics"`），并通过 [`crate::runs::Runs`]
//! 暂存一份给测试（以及下一批的 HTTP 暴露）读取。
//!
//! **不改协议**：指标不进 `turn_completed` 帧。协议字段加在别的分支上会打架，
//! 而且"为什么慢"是运维问题，不是客户端契约。
//!
//! # 为什么是这几个字段
//!
//! 把"慢"拆成可以互相排除的四种：首包、缓冲、模型、前端。
//!
//! - `ttft_ms` 大而 `chunk_gap_*` 正常 → **上游 / 模型首包慢**：请求已经出去，
//!   第一个 token 迟迟不来；后续增量按正常节奏到。看上游、看排队、看首 token 延迟，
//!   不是"我们的循环慢"。
//! - `chunk_gap_p95_ms ≫ chunk_gap_p50_ms` → **某处在缓冲**：nginx 的 `proxy_buffering`、
//!   中间层合并写、锁上等待、或客户端慢导致 `broadcast` 背压。p50 是常态间隔，
//!   p95 被拖长说明"偶发但严重"的停顿，通常就是缓冲窗口的指纹。
//! - `chars_per_sec` 低但 `chunk_gap_*` 正常 → **模型本身慢**：帧按正常节奏到，
//!   只是每帧很小；吞吐低在生成侧，不在传输侧。
//! - `chars_per_sec` 正常但用户觉得慢 → **前端揭示 / 渲染**：服务端已经把字按正常
//!   速率发出去了，慢在浏览器侧的揭示动画、组件重渲染、或客户端消费（不是后端问题）。
//!
//! # 精确计时 vs 帧时间（哪些可信、哪些是近似）
//!
//! | 字段 | 来源 | 精度 |
//! |------|------|------|
//! | `model_ms` | API 层用 [`TimedModel`] 包住 `Arc<dyn Model>`，逐次累加 `complete` / `stream` 的墙钟 | **精确**（本回合每次模型尝试之和；压缩摘要也计入；引擎重试之间的退避 `sleep` 不计入） |
//! | `tool_ms` | API 层用 [`TimedTool`] 包住每个工具，累加已返回的 `Tool::call` 的墙钟 | **精确到每次已返回的调用**（并行工具会重叠计，所以是"累计工具时间"而不是墙钟窗口） |
//! | `persist_ms` | writer 任务用 `Instant` 包住每次批量 `append` | **精确** |
//! | `first_frame_ms` / `ttft_ms` / `chunk_gap_*` / `chars` | [`HubSink`](crate::conversation) 在每帧 `emit` 时打点 | **帧时间**：这是帧真正离开本进程、进入广播通道的时刻，是 SSE 客户端能观察到的最早时间；它不等于模型内部生成时刻（那需要改 `roostbot-agent`，不在本批白名单里） |
//! | `total_ms` | `spawn_run` 起跑（≈ POST 校验完成后）到回合终态落库 | 墙钟（含落库与变更流之外的部分） |
//!
//! `ttft_ms` 只认 `ItemDelta`：推理（`Reasoning`）目前在映射层是**一次性快照**
//! （`item_started` + `item_completed`，不是增量），所以纯推理回合的 `ttft_ms`
//! 会是 `None`。若以后把推理改成增量，这里自动跟随，不用改口径。
//!
//! 另一个口径提醒：这些数是**整个回合**的聚合。跨步骤的停顿（例如中间执行了 5s
//! 工具）会同时抬高 `chunk_gap_p95_ms`、拉低 `chars_per_sec`、并把 `total_ms`
//! 撑大；要先用 `tool_ms` / `model_ms` 把这段从"模型 / 传输"里扣出去，再下结论。
//! 并行工具还会让 `tool_ms` 大于墙钟窗口（它记的是"累计工具时间"）。
//!
//! # 与 dsalpha 的对照
//!
//! dsalpha 服务端有约 100ms 的合并窗口，我们**没有**。这批指标能直接看出来：
//! 有合并窗口时帧间隔会被量化到窗口长度附近，`chunk_gap_p50_ms` 会贴在 ~100ms，
//! 且 `chunk_gap_p95_ms ≈ chunk_gap_p50_ms`（等间隔），但 `chars_per_sec` 仍然正常
//! （因为每帧变大、吞吐不变）。反过来，模型自身慢的特征是 `chunk_gap_p50_ms` 很小
//! （帧来得很勤）而 `chars_per_sec` 低。**区分字段是 `chunk_gap_p50_ms` +
//! `chars_per_sec` 的组合**：前者贴近某个固定窗口、后者不低 → 缓冲/合并；
//! 前者很小、后者低 → 模型生成慢。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, PieceSink};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::RunId;

/// 一个回合的流式指标（字段名就是日志字段名，固定不改）。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamMetrics {
    /// 起跑 → 第一帧（`turn_started`）。
    ///
    /// 一帧都没发出去（起跑前就失败）时等于 `total_ms`：把"整段都是首帧延迟"算进去，
    /// 避免失败回合出现"首帧 0ms"的假象。
    pub first_frame_ms: u64,
    /// 起跑 → 第一个 `ItemDelta`（正文增量）。没有正文增量时为 `None`。
    pub ttft_ms: Option<u64>,
    /// 模型调用累计耗时（毫秒）。
    pub model_ms: u64,
    /// 工具执行累计耗时（毫秒；并行工具会重叠计）。
    pub tool_ms: u64,
    /// writer 落库累计耗时（毫秒；批量写，应该很小）。
    pub persist_ms: u64,
    /// 收到的 delta 数。
    pub chunks: u32,
    /// 累计**正文增量**字符数（按 `char` 计，不是字节：中文按 1 个字符算）。
    pub chars: u64,
    /// 相邻 delta 间隔的 p50（毫秒）。
    pub chunk_gap_p50_ms: u64,
    /// 相邻 delta 间隔的 p95（毫秒）。
    pub chunk_gap_p95_ms: u64,
    /// 生成阶段的字符吞吐：`chars / (最后一个 delta - 第一个 delta)`。
    ///
    /// 用**生成窗口**而不是 `total_ms` 做分母：首包慢不应该被算成"生成慢"，否则
    /// `ttft` 大、`chars_per_sec` 低会把两种病因混在一起。只有一个 delta（窗口
    /// 为 0）时退回 `total_ms`；`total_ms` 也为 0 时返回 `0.0`（不做除零）。
    pub chars_per_sec: f64,
    /// 起跑 → 回合终态落库（毫秒）。
    pub total_ms: u64,
}

impl StreamMetrics {
    /// 由纯采样算出指标。时间都是**相对起跑的毫秒偏移**，所以单测可以构造任意序列，
    /// 不依赖真实时钟、不依赖模型。
    #[must_use]
    pub fn from_samples(samples: TurnSamples) -> Self {
        let TurnSamples {
            first_frame_ms,
            mut delta_offsets_ms,
            chars,
            model_ms,
            tool_ms,
            persist_ms,
            total_ms,
        } = samples;
        // delta 按到达顺序记录，理论上已有序；排序让 p50/p95 与窗口计算都对乱序输入成立。
        delta_offsets_ms.sort_unstable();
        let chunks = u32::try_from(delta_offsets_ms.len()).unwrap_or(u32::MAX);
        let ttft_ms = delta_offsets_ms.first().copied();
        let (chunk_gap_p50_ms, chunk_gap_p95_ms) = gap_percentiles(&delta_offsets_ms);
        Self {
            first_frame_ms: first_frame_ms.unwrap_or(total_ms),
            ttft_ms,
            model_ms,
            tool_ms,
            persist_ms,
            chunks,
            chars,
            chunk_gap_p50_ms,
            chunk_gap_p95_ms,
            chars_per_sec: chars_per_sec(chars, &delta_offsets_ms, total_ms),
            total_ms,
        }
    }

    /// 回合结束的**唯一**一条结构化日志。
    ///
    /// 字段名与结构体字段一一对应（`target` 固定），方便日志查询按
    /// `target=roostbot::stream_metrics` + 字段名过滤。`ttft_ms` 是 `Option`：
    /// 没有正文增量时输出 `None`（而不是伪造 0）。
    pub fn log(&self, run_id: RunId) {
        tracing::info!(
            target: "roostbot::stream_metrics",
            run_id = %run_id,
            first_frame_ms = self.first_frame_ms,
            ttft_ms = self.ttft_ms,
            model_ms = self.model_ms,
            tool_ms = self.tool_ms,
            persist_ms = self.persist_ms,
            chunks = self.chunks,
            chars = self.chars,
            chars_per_sec = self.chars_per_sec,
            chunk_gap_p50_ms = self.chunk_gap_p50_ms,
            chunk_gap_p95_ms = self.chunk_gap_p95_ms,
            total_ms = self.total_ms,
            "stream_metrics"
        );
    }
}

impl std::fmt::Display for StreamMetrics {
    /// 与日志同字段名的一行（测试用它断言"字段齐全"，人也能直接读）。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "first_frame_ms={} ttft_ms={:?} model_ms={} tool_ms={} persist_ms={} chunks={} \
             chars={} chars_per_sec={:.1} chunk_gap_p50_ms={} chunk_gap_p95_ms={} total_ms={}",
            self.first_frame_ms,
            self.ttft_ms,
            self.model_ms,
            self.tool_ms,
            self.persist_ms,
            self.chunks,
            self.chars,
            self.chars_per_sec,
            self.chunk_gap_p50_ms,
            self.chunk_gap_p95_ms,
            self.total_ms,
        )
    }
}

/// 一个回合的**原始采样**：全部是相对起跑的毫秒偏移，[`StreamMetrics::from_samples`]
/// 是纯函数，因此口径可以只用构造的序列验证。
#[derive(Debug, Clone, Default)]
pub struct TurnSamples {
    pub first_frame_ms: Option<u64>,
    /// 每个正文 delta 的到达偏移（顺序即到达顺序）。
    pub delta_offsets_ms: Vec<u64>,
    pub chars: u64,
    pub model_ms: u64,
    pub tool_ms: u64,
    pub persist_ms: u64,
    pub total_ms: u64,
}

/// 一回合的写点累积器：线程安全（`Arc<MetricsRecorder>` 同时给 sink / writer /
/// 模型与工具装饰器用），`finish` 之后只是快照，不消耗它。
#[derive(Debug)]
pub struct MetricsRecorder {
    started: Instant,
    raw: Mutex<Raw>,
}

#[derive(Debug)]
struct Raw {
    first_frame: Option<Instant>,
    /// 正文 delta 的到达偏移（毫秒）。逐帧记录，量级是"一回合的增量数"。
    delta_offsets_ms: Vec<u64>,
    chars: u64,
    /// 真正进入 `Tool::call` 的工具调用次数（`TimedTool` 每次入口 +1）。
    ///
    /// 口径：**进过工具实现**的调用；引擎找不到工具 / 审批拒绝等没走到
    /// `Tool::call` 的不会计入。计数在 await 之前，所以被超时 / 取消丢弃的调用
    /// 也会计入（此时只有次数、没有耗时——`tool_ms` 仍只统计跑完的调用）。
    tool_calls: u64,
    model: Duration,
    tool: Duration,
    persist: Duration,
}

impl Default for MetricsRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRecorder {
    /// 从"起跑"开始计时。调用点应尽量靠近 POST 校验结束（`spawn_run` 入口）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            raw: Mutex::new(Raw {
                first_frame: None,
                delta_offsets_ms: Vec::new(),
                chars: 0,
                tool_calls: 0,
                model: Duration::ZERO,
                tool: Duration::ZERO,
                persist: Duration::ZERO,
            }),
        }
    }

    /// 记第一帧（只会生效一次）。
    pub fn record_frame(&self) {
        let mut raw = self.raw.lock().expect("指标锁未被毒化");
        if raw.first_frame.is_none() {
            raw.first_frame = Some(Instant::now());
        }
    }

    /// 记一个正文 delta：到达偏移 + 字符数。`chars` 是 `char` 数（不是字节）。
    pub fn record_delta(&self, chars: usize) {
        let mut raw = self.raw.lock().expect("指标锁未被毒化");
        raw.delta_offsets_ms.push(offset_ms(self.started.elapsed()));
        raw.chars = raw
            .chars
            .saturating_add(u64::try_from(chars).unwrap_or(u64::MAX));
    }

    /// 累加一次模型调用的墙钟（`TimedModel` 用）。
    pub fn add_model_time(&self, elapsed: Duration) {
        let mut raw = self.raw.lock().expect("指标锁未被毒化");
        raw.model = raw.model.saturating_add(elapsed);
    }

    /// 累加一次工具调用的墙钟（`TimedTool` 用）。
    pub fn add_tool_time(&self, elapsed: Duration) {
        let mut raw = self.raw.lock().expect("指标锁未被毒化");
        raw.tool = raw.tool.saturating_add(elapsed);
    }

    /// 记一次工具调用（`TimedTool` 用）：`Tool::call` 进一次就记一次，失败也算。
    pub fn record_tool_call(&self) {
        let mut raw = self.raw.lock().expect("指标锁未被毒化");
        raw.tool_calls = raw.tool_calls.saturating_add(1);
    }

    /// 本回合已开始执行的工具调用次数（`turn_tool_calls` 的数据源）。
    #[must_use]
    pub fn tool_calls(&self) -> u64 {
        self.raw.lock().expect("指标锁未被毒化").tool_calls
    }

    /// 累加一次批量落库的墙钟（writer 用）。
    pub fn add_persist_time(&self, elapsed: Duration) {
        let mut raw = self.raw.lock().expect("指标锁未被毒化");
        raw.persist = raw.persist.saturating_add(elapsed);
    }

    /// 起跑至今的墙钟（回合结束时先取这个，再落终态之后的日志就不会把它拖长）。
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// 以"现在"为 `total_ms` 生成指标。
    #[must_use]
    pub fn finish(&self) -> StreamMetrics {
        self.finish_at(self.elapsed())
    }

    /// 以给定的 `total_ms` 生成指标（回合终态落库那一刻调用，口径确定）。
    #[must_use]
    pub fn finish_at(&self, total: Duration) -> StreamMetrics {
        let raw = self.raw.lock().expect("指标锁未被毒化");
        StreamMetrics::from_samples(TurnSamples {
            first_frame_ms: raw
                .first_frame
                .map(|at| offset_ms(at.saturating_duration_since(self.started))),
            delta_offsets_ms: raw.delta_offsets_ms.clone(),
            chars: raw.chars,
            model_ms: offset_ms(raw.model),
            tool_ms: offset_ms(raw.tool),
            persist_ms: offset_ms(raw.persist),
            total_ms: offset_ms(total),
        })
    }
}

/// `Duration` → 毫秒（饱和，不让超大时长回绕）。
fn offset_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// 相邻 delta 的间隔（毫秒）。
fn chunk_gaps(offsets_ms: &[u64]) -> Vec<u64> {
    offsets_ms
        .windows(2)
        .map(|window| window[1].saturating_sub(window[0]))
        .collect()
}

/// (p50, p95)。空序列（0 或 1 个 delta）返回 `(0, 0)`。
fn gap_percentiles(offsets_ms: &[u64]) -> (u64, u64) {
    let gaps = chunk_gaps(offsets_ms);
    if gaps.is_empty() {
        return (0, 0);
    }
    let mut sorted = gaps;
    sorted.sort_unstable();
    (
        nearest_rank_percentile(&sorted, 50),
        nearest_rank_percentile(&sorted, 95),
    )
}

/// 最近秩（nearest-rank）分位数：`rank = ceil(p/100 * n)`，取 `sorted[rank-1]`。
///
/// 取最近秩而不是线性插值：延迟分位数要"真实观察到过的值"，插值出来的 37.5ms
/// 在排查时没有意义。序列必须非空且已排序。
fn nearest_rank_percentile(sorted: &[u64], percentile: u32) -> u64 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len() as u64;
    let rank = (u64::from(percentile) * n).div_ceil(100).max(1);
    let index = usize::try_from(rank.min(n).saturating_sub(1)).unwrap_or(0);
    sorted[index]
}

/// 生成阶段的字符吞吐（见 [`StreamMetrics::chars_per_sec`] 的分母说明）。
#[allow(clippy::cast_precision_loss)]
fn chars_per_sec(chars: u64, offsets_ms: &[u64], total_ms: u64) -> f64 {
    let span_ms = match (offsets_ms.first(), offsets_ms.last()) {
        (Some(first), Some(last)) => last.saturating_sub(*first),
        _ => 0,
    };
    let denominator_ms = if span_ms > 0 { span_ms } else { total_ms };
    if denominator_ms == 0 {
        return 0.0;
    }
    chars as f64 * 1_000.0 / denominator_ms as f64
}

/// 包一层模型：逐次累加 `complete` / `stream` 的墙钟（精确，不需要改 `roostbot-agent`）。
///
/// 只用于**本回合的模型句柄**；压缩摘要复用同一个句柄，因此摘要的模型时间也计入
/// `model_ms`（它确实是本回合花在模型上的时间）。引擎重试之间的退避 `sleep` 在
/// `roostbot-agent` 里，不在 `stream` 里，所以不计入。
#[derive(Debug)]
pub(crate) struct TimedModel {
    inner: Arc<dyn Model>,
    recorder: Arc<MetricsRecorder>,
    /// 指标句柄（未配置时 no-op；`stream_metrics` 的日志不受影响）。
    telemetry: roostbot_telemetry::Telemetry,
    /// 模型身份（label）：provider 与目录 key，来自起跑时的目录解析。
    provider: String,
    model_key: String,
}

impl TimedModel {
    pub(crate) fn new(
        inner: Arc<dyn Model>,
        recorder: Arc<MetricsRecorder>,
        telemetry: roostbot_telemetry::Telemetry,
        provider: String,
        model_key: String,
    ) -> Self {
        Self {
            inner,
            recorder,
            telemetry,
            provider,
            model_key,
        }
    }

    /// 一次模型调用的指标：次数 / 耗时 / 用量（日志口径不变，只是多一个出口）。
    ///
    /// 重试会多次调用 `complete` / `stream`，所以这里每次调用都计一次——
    /// `model_calls_total{outcome="error"}` 因此能反映真实的上游失败率。
    fn record(&self, kind: &str, elapsed: Duration, result: &Result<ModelResponse, ModelError>) {
        let outcome = if result.is_ok() { "ok" } else { "error" };
        self.telemetry
            .model_call(&self.provider, &self.model_key, outcome);
        self.telemetry
            .model_duration(&self.model_key, kind, elapsed.as_secs_f64());
        if let Ok(response) = result {
            // Usage 不是 Copy：这里只读三个计数，借用即可（别把整份用量拷出来）。
            let usage = &response.usage;
            self.telemetry
                .model_tokens(&self.model_key, "input", usage.input_tokens);
            self.telemetry
                .model_tokens(&self.model_key, "output", usage.output_tokens);
            self.telemetry
                .model_tokens(&self.model_key, "cache_read", usage.cache_read_tokens);
            // 写入缓存的量也要能看见：只有写没有读 = 前缀一直在变（或者根本没复用）。
            self.telemetry
                .model_tokens(&self.model_key, "cache_write", usage.cache_write_tokens);
            // 命中率用单次调用的 usage 算，端口与日志同一口径（`Usage::cache_hit_ratio`）。
            if let Some(ratio) = usage.cache_hit_ratio() {
                self.telemetry
                    .model_prefix_cache_hit_ratio(&self.model_key, ratio);
            }
        }
    }
}

#[async_trait]
impl Model for TimedModel {
    /// 转发真实适配器的模型标签（`model.call` span / `model_retries_total{model}`）。
    ///
    /// 不转发的话引擎只能看到默认 `None`，生产回合的模型身份会全部退化成
    /// `unknown`（CodeRabbit review round 1）。
    fn label(&self) -> Option<&str> {
        self.inner.label()
    }

    /// 多模态能力跟随被包装的适配器（issue #191）。
    fn supports_images(&self) -> bool {
        self.inner.supports_images()
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        let started = Instant::now();
        let result = self.inner.complete(request).await;
        let elapsed = started.elapsed();
        self.recorder.add_model_time(elapsed);
        self.record("complete", elapsed, &result);
        result
    }

    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        let started = Instant::now();
        let result = self.inner.stream(request, sink).await;
        let elapsed = started.elapsed();
        self.recorder.add_model_time(elapsed);
        self.record("stream", elapsed, &result);
        result
    }
}

/// 包一层工具：累加每次 `Tool::call` 的墙钟（精确）。
///
/// 只转发 `spec` / `supports_parallel` / `requires_approval`：审批与并行判定的口径
/// 必须仍是工具自己的，装饰器不能改变工具面的语义。
#[derive(Debug)]
pub(crate) struct TimedTool {
    inner: Arc<dyn Tool>,
    recorder: Arc<MetricsRecorder>,
}

#[async_trait]
impl Tool for TimedTool {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn supports_parallel(&self) -> bool {
        self.inner.supports_parallel()
    }

    fn requires_approval(&self) -> bool {
        self.inner.requires_approval()
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        // 先计数再等：超时或取消会丢弃执行中的 future。
        self.recorder.record_tool_call();
        let started = Instant::now();
        let result = self.inner.call(ctx, args).await;
        self.recorder.add_tool_time(started.elapsed());
        result
    }
}

/// 把最终工具面里的每个工具换成 [`TimedTool`]。
///
/// 必须在**所有注册之后**调用（内置、身份窄化、direct、PTC 二次装配都完成）：
/// 早一步包，后注册的工具就没有计时。包之后 `spec` 不变，广告给模型的签名不受影响。
pub(crate) fn timed_tools(registry: ToolRegistry, recorder: &Arc<MetricsRecorder>) -> ToolRegistry {
    let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
    for name in names {
        if let Some(tool) = registry.get(&name) {
            registry.register(Arc::new(TimedTool {
                inner: tool,
                recorder: Arc::clone(recorder),
            }));
        }
    }
    registry
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use roostbot_core::RunId;

    use super::*;

    fn samples(offsets: &[u64], chars: u64, total_ms: u64) -> TurnSamples {
        TurnSamples {
            first_frame_ms: Some(3),
            delta_offsets_ms: offsets.to_vec(),
            chars,
            model_ms: 10,
            tool_ms: 1,
            persist_ms: 2,
            total_ms,
        }
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "期望 {expected}，实际 {actual}"
        );
    }

    /// 有 delta：ttft = 第一个 delta 的偏移；无 delta：`None`（不是 0）。
    #[test]
    fn ttft_is_first_delta_offset_and_none_without_deltas() {
        let with = StreamMetrics::from_samples(samples(&[120, 180, 240], 9, 300));
        assert_eq!(with.ttft_ms, Some(120));
        assert_eq!(with.chunks, 3);

        let without = StreamMetrics::from_samples(samples(&[], 0, 250));
        assert_eq!(without.ttft_ms, None);
        assert_eq!(without.chunks, 0);
        assert_eq!(without.first_frame_ms, 3);
        assert_eq!(without.chunk_gap_p50_ms, 0);
        assert_eq!(without.chunk_gap_p95_ms, 0);
    }

    /// 一帧都没发出去时，`first_frame_ms` 退回 `total_ms`（不伪造 0）。
    #[test]
    fn first_frame_falls_back_to_total_when_no_frame_was_sent() {
        let metrics = StreamMetrics::from_samples(TurnSamples {
            first_frame_ms: None,
            total_ms: 42,
            ..TurnSamples::default()
        });
        assert_eq!(metrics.first_frame_ms, 42);
    }

    /// 间隔分位数：空 / 单点 / 等间隔 / 抖动。
    #[test]
    fn gap_percentiles_cover_empty_single_even_and_jitter() {
        // 空：没有 delta。
        let empty = StreamMetrics::from_samples(samples(&[], 0, 10));
        assert_eq!((empty.chunk_gap_p50_ms, empty.chunk_gap_p95_ms), (0, 0));

        // 单点：只有一个 delta → 没有间隔。
        let single = StreamMetrics::from_samples(samples(&[17], 4, 20));
        assert_eq!((single.chunk_gap_p50_ms, single.chunk_gap_p95_ms), (0, 0));

        // 等间隔：每 20ms 一帧。
        let even = StreamMetrics::from_samples(samples(&[0, 20, 40, 60], 12, 70));
        assert_eq!((even.chunk_gap_p50_ms, even.chunk_gap_p95_ms), (20, 20));

        // 抖动：gaps = [7, 8, 25]；p50 = 8（最近秩第 2 个），p95 = 25（第 3 个）。
        let jitter = StreamMetrics::from_samples(samples(&[0, 7, 15, 40], 12, 50));
        assert_eq!(jitter.chunk_gap_p50_ms, 8);
        assert_eq!(jitter.chunk_gap_p95_ms, 25);
    }

    /// 吞吐按生成窗口算：首包慢不拖低 chars_per_sec。
    #[test]
    fn chars_per_sec_uses_the_generation_window() {
        // 从 200ms 到 1200ms 生成 100 个字符：生成窗口 1000ms → 100 chars/s。
        // 总时长被首包拖到 5s，但生成速率不应因此变低。
        let metrics = StreamMetrics::from_samples(TurnSamples {
            first_frame_ms: Some(5),
            delta_offsets_ms: vec![200, 700, 1_200],
            chars: 100,
            model_ms: 1_000,
            tool_ms: 0,
            persist_ms: 1,
            total_ms: 5_000,
        });
        assert_eq!(metrics.ttft_ms, Some(200));
        approx(metrics.chars_per_sec, 100.0);
    }

    /// 只有一个 delta 时窗口为 0：退回 `total_ms`；`total_ms` 也为 0 时返回 0（不除零）。
    #[test]
    fn chars_per_sec_survives_zero_window_and_zero_total() {
        let one_delta = StreamMetrics::from_samples(samples(&[500], 10, 2_000));
        approx(one_delta.chars_per_sec, 5.0);

        let zero_total = StreamMetrics::from_samples(TurnSamples {
            delta_offsets_ms: vec![100, 100],
            chars: 10,
            total_ms: 0,
            ..TurnSamples::default()
        });
        approx(zero_total.chars_per_sec, 0.0);
        assert!(zero_total.chars_per_sec.is_finite());

        let empty = StreamMetrics::from_samples(TurnSamples::default());
        approx(empty.chars_per_sec, 0.0);
    }

    /// 乱序输入也按到达顺序之外的正确口径算（排序后再求间隔）。
    #[test]
    fn unsorted_offsets_are_normalized() {
        let metrics = StreamMetrics::from_samples(samples(&[40, 0, 20], 6, 50));
        assert_eq!(metrics.ttft_ms, Some(0));
        assert_eq!(metrics.chunk_gap_p50_ms, 20);
        assert_eq!(metrics.chunk_gap_p95_ms, 20);
    }

    fn model_request() -> ModelRequest {
        ModelRequest {
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        }
    }

    /// 睡 20ms 的模型：证明 `TimedModel` 记的是真实墙钟（而不是帧时间）。
    #[derive(Debug)]
    struct SlowModel;

    #[async_trait]
    impl Model for SlowModel {
        async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(ModelResponse::default())
        }
    }

    #[tokio::test]
    async fn timed_model_accumulates_real_model_time() {
        let recorder = Arc::new(MetricsRecorder::new());
        let model = TimedModel::new(
            Arc::new(SlowModel),
            recorder.clone(),
            roostbot_telemetry::Telemetry::disabled(),
            "test".to_owned(),
            "slow".to_owned(),
        );
        model.complete(&model_request()).await.expect("模型成功");
        // 默认 `stream` 退化为一次 `complete`：它也应该被计时（只计一次）。
        let mut sink = |_piece: roostbot_agent::model::StreamPiece| {};
        model
            .stream(&model_request(), &mut sink)
            .await
            .expect("流式成功");
        let metrics = recorder.finish_at(recorder.elapsed());
        assert!(
            metrics.model_ms >= 30,
            "两次 20ms 的调用至少要记 30ms（容差给调度）: {metrics:?}"
        );
    }

    /// 睡 20ms 的工具：证明 `timed_tools` 的装饰器真的包住了 `Tool::call`。
    #[derive(Debug)]
    struct SlowTool;

    #[async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "slow".to_owned(),
                description: "慢工具".to_owned(),
                parameters: serde_json::Value::Null,
            }
        }

        fn supports_parallel(&self) -> bool {
            false
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(ToolOutput::text("ok"))
        }
    }

    #[tokio::test]
    async fn timed_tools_accumulates_real_tool_time_and_keeps_the_surface() {
        let recorder = Arc::new(MetricsRecorder::new());
        let registry = ToolRegistry::new();
        registry.register(Arc::new(SlowTool));
        let registry = timed_tools(registry, &recorder);

        let tool = registry.get("slow").expect("工具还在");
        // 装饰器不能改变工具面的语义（并行判定必须还是工具自己的）。
        assert_eq!(registry.specs()[0].name, "slow");
        assert!(!registry.surface().supports_parallel("slow"));

        let ctx = ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        };
        tool.call(&ctx, serde_json::json!({}))
            .await
            .expect("工具成功");

        let metrics = recorder.finish_at(recorder.elapsed());
        assert!(
            metrics.tool_ms >= 15,
            "20ms 的工具调用必须被记进 tool_ms: {metrics:?}"
        );
        // 失败/成功都算一次；这里只验证装饰器确实在 `Tool::call` 入口记了数。
        assert_eq!(recorder.tool_calls(), 1, "一次调用只记一次");
        tool.call(&ctx, serde_json::json!({}))
            .await
            .expect("工具成功");
        assert_eq!(recorder.tool_calls(), 2, "两次调用累计两次");

        // 第一次 poll 已进入工具，随后丢弃 future 来模拟取消。
        let mut cancelled = tool.call(&ctx, serde_json::json!({}));
        let mut poll_ctx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(cancelled.as_mut().poll(&mut poll_ctx).is_pending());
        drop(cancelled);
        assert_eq!(recorder.tool_calls(), 3, "取消的调用也计入次数");
    }

    /// tracing 捕获器：把格式化后的日志写进共享缓冲。
    #[derive(Debug, Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Capture {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("锁未被毒化").clone()).expect("UTF-8")
        }
    }

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("锁未被毒化").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// 日志字段齐全：每个结构体字段都能在日志行里按名字检索。
    #[test]
    fn log_line_contains_every_documented_field() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let metrics = StreamMetrics::from_samples(samples(&[10, 30, 60], 12, 80));
        tracing::subscriber::with_default(subscriber, || {
            metrics.log(RunId::now());
        });
        let log = capture.text();
        assert!(log.contains("stream_metrics"), "日志里要有消息名: {log}");
        for field in [
            "first_frame_ms=",
            "ttft_ms=",
            "model_ms=",
            "tool_ms=",
            "persist_ms=",
            "chunks=",
            "chars=",
            "chars_per_sec=",
            "chunk_gap_p50_ms=",
            "chunk_gap_p95_ms=",
            "total_ms=",
        ] {
            assert!(log.contains(field), "缺字段 {field}: {log}");
        }
        assert!(log.contains("ttft_ms=10"), "ttft 必须是数值: {log}");
        assert!(log.contains("chunks=3"), "chunks 必须是 3: {log}");
    }

    /// `Display` 与日志同字段名（人读 / 断言都够用）。
    #[test]
    fn display_exposes_the_same_field_names() {
        let shown = StreamMetrics::from_samples(samples(&[10, 30], 6, 40)).to_string();
        for field in [
            "first_frame_ms=",
            "ttft_ms=",
            "model_ms=",
            "tool_ms=",
            "persist_ms=",
            "chunks=",
            "chars=",
            "chars_per_sec=",
            "chunk_gap_p50_ms=",
            "chunk_gap_p95_ms=",
            "total_ms=",
        ] {
            assert!(shown.contains(field), "Display 缺字段 {field}: {shown}");
        }
    }
}

//! 循环本身：流式、取消、工具超时、审批钩子、用量累计。
//!
//! 不变量（改动时不要破坏）：
//! 1. 每个回合**恰好**一个终态事件（`RunFinished`）；
//! 2. 工具失败不终止回合，而是作为 tool 消息回给模型；
//! 3. 取消是协作式的：在检查点退出并发终态，不靠 drop future；
//! 4. 流式增量只发一次（发出后不再用 `response.text` 重复发）；
//! 5. 工具可以并发执行，但事件按**原始调用顺序**发（重放稳定）；
//! 6. 已发出流式增量后不再重试采样（否则正文会重复）；
//! 7. 一步之内广告给模型的工具与实际能执行的工具来自同一份快照（见 `ToolSurface`）。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::Instrument;

use roostbot_telemetry::Telemetry;

use crate::cancel::{CancelReason, Cancellation};
use crate::compression::ContextCompression;
use crate::event::{AgentEvent, AgentStatus, ToolOutcome};
use crate::inbox::{AgentInbox, InboxDisposition, InboxKind};
use crate::message::{Message, Role, ToolCall};
use crate::middleware::{Flow, MiddlewareChain, TurnCtx};
use crate::model::{Model, ModelError, ModelRequest, ModelUsage, StreamPiece, Usage};
use crate::prefix_diag::{FoldSeam, PrefixDiag};
use crate::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};

/// 工具闸门的许可：读（可并发）或写（互斥）。
///
/// 用 `owned` 守卫是因为许可要在 `spawn` 之后仍存活，与 `Arc<RwLock<()>>` 的生命周期解耦。
/// 守卫本身只承担"持有即占锁"的作用，所以字段刻意不读。
#[allow(dead_code)]
enum GatePermit {
    Read(tokio::sync::OwnedRwLockReadGuard<()>),
    Write(tokio::sync::OwnedRwLockWriteGuard<()>),
}

/// 单步缓存命中率低于这个值时 `WARN`（普通回合的目标线）。
///
/// 长回合（>5 步）的正常值接近 1.0；掉到 0.9 以下说明某一步改写了已发过的前缀，
/// 值得在日志里直接定位（`step` 字段与同一步的 series 事件对照）。
pub const CACHE_HIT_RATIO_WARN: f64 = 0.9;

/// 单个工具调用的默认超时。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// 回合内模型调用最多重试几次（不含首次尝试）。默认 3 次。
pub const DEFAULT_MAX_MODEL_RETRIES: u32 = 3;

/// `retry` 帧里给客户端的**自动重试预算**（issue #122，ADR 0023）。
///
/// 与 [`DEFAULT_MAX_MODEL_RETRIES`] 是两件事：前者是引擎在同一个 run 内对模型
/// 调用的重试；这个是失败**之后**客户端可以再发几次 `POST /threads/{id}/retry`
/// 的建议值。客户端另有自己的上限，二者取小。
pub const DEFAULT_AUTO_RETRY_MAX: u32 = 3;

/// 重试退避的基数：第 n 次重试前等 `base * 2^(n-1)`。默认 250ms。
pub const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

/// 取消轮询间隔。`Cancellation` 只有同步查询，引擎在等工具时按这个间隔轮询。
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// `max_steps` 的硬上限。超过按上限归一（防止配置手滑把回合拖到不可控）。
pub const MAX_STEPS_CAP: u32 = 10_000;

/// 步数预算的软着陆触发点：80%（向上取整）。`max_steps < 2` 时不注入。
#[must_use]
#[allow(clippy::cast_lossless, clippy::cast_possible_truncation)]
pub const fn handoff_step(max_steps: u32) -> u32 {
    if max_steps < 2 {
        return 0;
    }
    ((max_steps as u64 * 4).div_ceil(5)) as u32
}

/// 归一化 `max_steps`：0 → 1，超过 [`MAX_STEPS_CAP`] → 上限；非法值告警。
#[must_use]
pub fn normalize_max_steps(raw: u32) -> u32 {
    match raw {
        0 => {
            tracing::warn!("ROOSTBOT_MAX_STEPS=0 没有意义，按 1 处理");
            1
        }
        steps if steps > MAX_STEPS_CAP => {
            tracing::warn!(
                steps,
                cap = MAX_STEPS_CAP,
                "ROOSTBOT_MAX_STEPS 过大，按上限处理"
            );
            MAX_STEPS_CAP
        }
        steps => steps,
    }
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error("超过最大步数 {0}，回合被中止")]
    StepLimit(u32),
    #[error("内部错误: {0}")]
    Internal(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineOutcome {
    Completed {
        text: String,
        usage: Usage,
    },
    Stopped {
        reason: String,
        usage: Usage,
    },
    Interrupted {
        reason: String,
        payload: serde_json::Value,
        usage: Usage,
    },
    /// 回合挂起，等外部条件满足后续跑（`ResumeCall::completed`）。
    ///
    /// 与 `Interrupted` 的区别在**由谁负责续跑**：审批中断后是用户作答，
    /// park 后是等待对象的终态（子代理结束 / 超时）。执行方必须已经持久化
    /// 依赖关系，否则这个回合就丢了。
    Parked {
        reason: String,
        payload: serde_json::Value,
        usage: Usage,
    },
}

impl EngineOutcome {
    #[must_use]
    pub const fn usage(&self) -> &Usage {
        match self {
            Self::Completed { usage, .. }
            | Self::Stopped { usage, .. }
            | Self::Interrupted { usage, .. }
            | Self::Parked { usage, .. } => usage,
        }
    }
}

/// 续跑：**审批已经结算**的一次工具调用，要在续跑回合的开头补上结果。
///
/// 背景（`ApprovalGate` 的终态中断）：中断发生在任何 `ToolCallStarted` 之前，
/// 所以被中断的调用**没有**进 items；不补的话，模型永远不知道它发起过这次调用。
/// 续跑回合把这个调用重新物化（`ToolCall` item + `ToolResult` item），
/// 然后照常进模型循环——历史里于是有 `assistant(tool_calls)` + `tool` 成对。
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeCall {
    pub call: ToolCall,
    /// `None` = 执行；`Some(reason)` = 用户拒绝，**不执行**，落一条失败结果。
    pub denied: Option<String>,
    /// 已经拿到的结果（park 唤醒）：`Some` 时**不执行工具**，直接落结果。
    ///
    /// 与 `denied` 互斥。park 的续跑走这条：等待期间子代理已经结束（或超时），
    /// 结果在唤醒时确定；重放 `wait_agent` 只会再查一次库，既不必要也不确定。
    pub completed: Option<CompletedCall>,
}

/// 一个**不需要再执行**的工具调用结果（park 唤醒 / 外部完成）。
#[derive(Debug, Clone, PartialEq)]
pub struct CompletedCall {
    /// 回给模型的正文（工具结果的 `content`，原样进模型上下文）。
    pub content: String,
    /// 前端预览 / `ToolResult.preview`。
    pub preview: String,
    /// 成功与否。失败时正文按 `ERROR: …` 形状进上下文（与引擎执行失败同口径）。
    pub ok: bool,
    /// 可渲染制品（park 唤醒通常没有）。
    pub artifact: Option<serde_json::Value>,
}

impl CompletedCall {
    /// 成功结果：`content`/`preview` 原样进上下文与历史。
    #[must_use]
    pub fn ok(content: impl Into<String>, preview: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            preview: preview.into(),
            ok: true,
            artifact: None,
        }
    }

    /// 失败结果：正文进模型上下文时会被加上 `ERROR: ` 前缀。
    #[must_use]
    pub fn failed(error: impl Into<String>) -> Self {
        let error = error.into();
        Self {
            content: error.clone(),
            preview: error,
            ok: false,
            artifact: None,
        }
    }
}

impl ResumeCall {
    /// 批准：真的执行这次调用。
    #[must_use]
    pub const fn approve(call: ToolCall) -> Self {
        Self {
            call,
            denied: None,
            completed: None,
        }
    }

    /// 拒绝：不执行，把 `reason` 作为失败结果回给模型。
    #[must_use]
    pub fn deny(call: ToolCall, reason: impl Into<String>) -> Self {
        Self {
            call,
            denied: Some(reason.into()),
            completed: None,
        }
    }

    /// 已经完成：不执行工具，直接把这个结果落进历史。
    #[must_use]
    pub fn completed(call: ToolCall, completed: CompletedCall) -> Self {
        Self {
            call,
            denied: None,
            completed: Some(completed),
        }
    }
}

pub struct Engine {
    model: Arc<dyn Model>,
    /// 主模型的目录 key（`models.json` 的 key，**不是** provider 的 model_id）。
    ///
    /// 只用于 issue #187 的观测口径（`model_fallback.from_model` / `Usage.model`）。
    /// `None` = 调用方没接线（老测试 / 直接构造 `Engine` 的地方），退化用 `label()`。
    primary_key: Option<String>,
    /// 主模型的 provider 名（issue #229 的 `model_usage[].provider`）。
    ///
    /// `None` = 调用方没接线；条目里 provider 也为 `None`，不编造。
    primary_provider: Option<String>,
    /// 本回合模型调用用量的来源标签（issue #229）。
    ///
    /// 普通回合 `None`；子代理线程由起跑方标成 `Some("subagent")`。
    usage_source: Option<String>,
    /// 本回合的模型调用是否走用户自带 key（BYOK）。
    ///
    /// 默认 `false`；目前由起跑方显式接线（目录解析还没有区分平台 key / 用户 key）。
    usage_byok: bool,
    /// 降级链（issue #187）。空 = 与引入降级前完全一样。
    fallbacks: Vec<FallbackModel>,
    tools: Arc<ToolRegistry>,
    middlewares: MiddlewareChain,
    max_steps: u32,
    /// 回合墙钟上限；只在**回合边界**检查（工具执行中不打断）。
    max_wall_clock: Option<Duration>,
    tool_timeout: Duration,
    max_model_retries: u32,
    retry_base_delay: Duration,
    cancellation: Option<Arc<dyn Cancellation>>,
    /// 每步请求组装前的上下文压缩。`None` = 与接入前完全一样（不压缩）。
    compression: Option<Arc<dyn ContextCompression>>,
    /// 线程收件箱（T9）。`None` = 与接入前完全一样（没有 steering / 排队）。
    inbox: Option<Arc<dyn AgentInbox>>,
    /// 续跑开头要补结果的工具调用（审批作答后）。空 = 与接入前完全一样。
    resume_calls: Vec<ResumeCall>,
    /// 被中断那一步的推理：审批续跑构造的 assistant 消息要带上它，
    /// 否则"带着工具结果再问模型"会被思考模式判 400。
    resume_reasoning: Option<String>,
    /// 大结果落盘的执行方（issue #189）。`None` = 不逐出（与接入前完全一样）。
    ///
    /// 以 trait 注入而不是让引擎写文件：工作区根目录只有装配方
    /// （`roostbot-api`）知道，`roostbot-agent` 不碰文件系统。
    large_result_evictor: Option<Arc<dyn crate::hygiene::LargeResultEvictor>>,
    /// 指标句柄。默认 [`Telemetry::disabled`]：未接入时所有打点都是 no-op。
    telemetry: Telemetry,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("tools", &self.tools)
            .field("middlewares", &self.middlewares.names())
            .field("max_steps", &self.max_steps)
            .field("max_wall_clock", &self.max_wall_clock)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_model_retries", &self.max_model_retries)
            .field("retry_base_delay", &self.retry_base_delay)
            .field("telemetry_enabled", &self.telemetry.enabled())
            .finish_non_exhaustive()
    }
}

impl Engine {
    pub fn new(
        model: Arc<dyn Model>,
        tools: Arc<ToolRegistry>,
        middlewares: MiddlewareChain,
        max_steps: u32,
    ) -> Self {
        Self {
            model,
            primary_key: None,
            primary_provider: None,
            usage_source: None,
            usage_byok: false,
            fallbacks: Vec::new(),
            tools,
            middlewares,
            max_steps: normalize_max_steps(max_steps),
            max_wall_clock: None,
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            max_model_retries: DEFAULT_MAX_MODEL_RETRIES,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            cancellation: None,
            compression: None,
            inbox: None,
            resume_calls: Vec::new(),
            resume_reasoning: None,
            large_result_evictor: None,
            telemetry: Telemetry::disabled(),
        }
    }

    /// 接入大结果逐出（issue #189）：工具结果超过
    /// [`crate::hygiene::LARGE_RESULT_BYTES`] 就交给 `evictor` 落盘。
    ///
    /// 默认不接 = 与接入前完全一样（结果原样进上下文）。
    #[must_use]
    pub fn with_large_result_evictor(
        mut self,
        evictor: Arc<dyn crate::hygiene::LargeResultEvictor>,
    ) -> Self {
        self.large_result_evictor = Some(evictor);
        self
    }

    /// 接入指标句柄（`AppState::telemetry`）。
    ///
    /// 默认 [`Telemetry::disabled`]：**不接也能跑**，所有打点退化成一次
    /// `Option` 判断。只加观测，不改循环语义。
    #[must_use]
    pub fn with_telemetry(mut self, telemetry: Telemetry) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// 模型标签：provider 的 `model_id`，未知时退化成 `"unknown"`。
    ///
    /// 只用于 span 字段与指标 label，**不进请求**。
    fn model_label(&self) -> &str {
        self.model.label().unwrap_or("unknown")
    }

    /// 主模型的目录 key（`model_fallback.from_model` / `Usage.model`）。
    fn primary_key(&self) -> String {
        self.primary_key
            .clone()
            .unwrap_or_else(|| self.model_label().to_owned())
    }

    /// 接线主模型的目录 key（issue #187）。不接时降级观测退化成 `label()`。
    #[must_use]
    pub fn with_model_key(mut self, key: impl Into<String>) -> Self {
        self.primary_key = Some(key.into());
        self
    }

    /// 接线主模型的 provider 名（issue #229）：进 `model_usage[].provider`。
    ///
    /// 不接时条目里的 provider 是 `None`，不拿 `label()` 之类的值冒充 provider。
    #[must_use]
    pub fn with_model_provider(mut self, provider: impl Into<String>) -> Self {
        self.primary_provider = Some(provider.into());
        self
    }

    /// 接线本回合模型用量的来源（issue #229）：子代理线程传 `"subagent"`。
    #[must_use]
    pub fn with_usage_source(mut self, source: impl Into<String>) -> Self {
        self.usage_source = Some(source.into());
        self
    }

    /// 本回合的模型调用是否走用户自带 key（issue #229 的 `model_usage[].byok`）。
    #[must_use]
    pub const fn with_usage_byok(mut self, byok: bool) -> Self {
        self.usage_byok = byok;
        self
    }

    /// 接线降级链（issue #187）：主模型**重试也救不回来**时按顺序尝试下一个。
    ///
    /// 两个触发条件缺一不可：错误是**可重试**类（429 / 5xx / 网络 / 超时），
    /// 且本步**还没吐过任何增量**（吐过再换模型会把两段半句话拼在一起）。
    ///
    /// 每个候选自带 `Arc<dyn Model>`：API 层给每个候选分别包了流式指标装饰器，
    /// 所以 `model_calls_total` / `model_duration` 记的是**真正被调用的**那个，
    /// 而不是主模型。空 `Vec` 与不接线等价。
    #[must_use]
    pub fn with_fallbacks(mut self, fallbacks: Vec<FallbackModel>) -> Self {
        self.fallbacks = fallbacks;
        self
    }

    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = timeout;
        self
    }

    /// 回合墙钟上限。`Duration::ZERO` = 关闭（与不设置等价）。
    ///
    /// 只在**回合边界**（每步开始、上一批工具已结束）检查；工具执行中不打断，
    /// 避免把一个已经产生副作用的命令杀掉。超限返回结构化 `Stopped`。
    #[must_use]
    pub fn with_max_wall_clock(mut self, limit: Duration) -> Self {
        self.max_wall_clock = (!limit.is_zero()).then_some(limit);
        self
    }

    /// 可重试错误的额外尝试次数（0 表示只试一次）。
    #[must_use]
    pub fn with_max_model_retries(mut self, retries: u32) -> Self {
        self.max_model_retries = retries;
        self
    }

    /// 退避基数：第 n 次重试前等 `base * 2^(n-1)`。
    #[must_use]
    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    #[must_use]
    pub fn with_cancellation(mut self, cancellation: Arc<dyn Cancellation>) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// 接入上下文压缩。
    ///
    /// 默认**只在回合边界压一次**（`run` 的步骤 0）；回合内只有实现方
    /// [`ContextCompression::needs_overflow_compaction`] 明确报告"不压就会超窗"时
    /// 才会中途压，并显式开新 series + `WARN`（见 `docs/design/prefix-cache.md` C）。
    #[must_use]
    pub fn with_compression(mut self, compression: Arc<dyn ContextCompression>) -> Self {
        self.compression = Some(compression);
        self
    }

    /// 接入线程收件箱（T9）。
    ///
    /// 每步组装请求前 claim steering；回合边界（**正常完成**与**被外部取消**）
    /// claim 一条 queued prompt。失败 / 中间件 Stop / 审批插断不 claim：
    /// 前两者自动开新回合会变成失败重试循环，后者要等人工恢复。
    #[must_use]
    pub fn with_inbox(mut self, inbox: Arc<dyn AgentInbox>) -> Self {
        self.inbox = Some(inbox);
        self
    }

    /// 续跑回合：开头先给这些**已结算审批**的调用补结果，再进模型循环。
    ///
    /// 引擎不会再问一次审批（那是刚答完的问题），执行/拒绝由 [`ResumeCall`] 决定。
    /// 这条路径产出的 item 与普通工具步完全同形（`ToolCallStarted` →
    /// `ToolCallFinished`），所以 `project()` 里 `assistant.tool_calls` 与
    /// `role=tool` 一定成对（见 `tests/tool_pairing.rs`）。
    #[must_use]
    pub fn with_resume_calls(mut self, calls: Vec<ResumeCall>) -> Self {
        self.resume_calls = calls;
        self
    }

    /// 续跑时补进 assistant 消息的推理（中断那一步的）。
    ///
    /// 只有思考模式的 provider 需要；普通模型传 `None` 即可（请求体不变）。
    #[must_use]
    pub fn with_resume_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.resume_reasoning = reasoning;
        self
    }

    fn cancel_reason_str(&self) -> &'static str {
        self.cancelled_reason().map_or("user", CancelReason::as_str)
    }

    fn cancelled_reason(&self) -> Option<CancelReason> {
        self.cancellation
            .as_ref()
            .filter(|flag| flag.is_cancelled())
            .map(|flag| flag.reason())
    }

    pub async fn run(&self, ctx: &mut TurnCtx<'_>) -> Result<EngineOutcome, EngineError> {
        ctx.emit(AgentEvent::RunStarted);

        match self.middlewares.before_turn(ctx).await {
            // `Refuse` 是调用级的（见 `Flow::Refuse`）：这里没有"这一次调用"可拒绝，
            // 按 Continue 处理，不悄悄结束回合。
            Flow::Continue | Flow::Refuse { .. } => {}
            Flow::Stop { reason } => {
                return self.finish_stopped(ctx, reason, Usage::default()).await;
            }
            Flow::Interrupt { reason, payload } => {
                return self
                    .finish_interrupted(ctx, reason, payload, Usage::default())
                    .await;
            }
            Flow::Park { reason, payload } => {
                return self
                    .finish_parked(ctx, reason, payload, Usage::default())
                    .await;
            }
        }

        let mut usage = Usage::default();
        // 墙钟从回合开始计时；只在回合边界检查（见 with_max_wall_clock）。
        let turn_started = Instant::now();
        let handoff_at = handoff_step(self.max_steps);
        let mut handoff_sent = false;

        // ---- 续跑：审批已结算的调用先补结果（不经过审批钩子）----
        //
        // 位置在循环之前：本步的请求必须已经带上 `assistant(tool_calls)` + `tool`，
        // 模型看到的是"我发起过这次调用，结果是……"，而不是从零重来。
        if !self.resume_calls.is_empty()
            && let Some(outcome) = self.run_resume_calls(ctx, usage.clone()).await?
        {
            return Ok(outcome);
        }
        // series 状态是**回合内**的：每次起跑一个新 `Engine`，第一请求就是回合的
        // 初始序列（编号 1，不单独发 marker——它不是"打断"）。跨回合能不能续上
        // 前缀，取决于消息/工具是否逐字节相同（由测试守）；series 的职责是把
        // "回合内为什么掉命中"归因到具体一步。
        let mut series_id: u64 = 1;
        let mut previous_prefix: Option<PrefixState> = None;
        // 前缀指纹（内容无关）：用来回答"这一步还能不能吃到上一步的缓存"。
        let mut previous_diag: Option<PrefixDiag> = None;
        // 折叠（压缩）接缝：折叠轮记下，下一轮比一次就清。
        let mut fold_seam: Option<FoldSeam> = None;

        for step in 0..self.max_steps {
            ctx.step = step;

            if let Some(reason) = self.cancelled_reason() {
                return self
                    .finish_cancelled(ctx, format!("已取消（{}）", reason.as_str()), usage)
                    .await;
            }

            // ---- 墙钟：只在回合边界检查 ----
            //
            // 位置在工具批次结束、下一步模型调用之前：工具执行中绝不打断。
            // 超限是**结构化 stopped**，不是错误；下一回合可以继续。
            if let Some(limit) = self.max_wall_clock {
                let elapsed = turn_started.elapsed();
                if elapsed >= limit {
                    let reason = format!(
                        "wall_clock_limit: 已用 {}ms，回合上限 {}ms（在回合边界停止）",
                        elapsed.as_millis(),
                        limit.as_millis()
                    );
                    tracing::info!(
                        elapsed_ms = elapsed.as_millis() as u64,
                        limit_ms = limit.as_millis() as u64,
                        step,
                        "turn wall clock budget exhausted"
                    );
                    return self.finish_stopped(ctx, reason, usage).await;
                }
            }

            // ---- 收件箱：每步组装请求前取走 steering ----
            //
            // 位置在压缩之后、工具面/请求之前：
            // * 压缩先把历史压到预算内，再把新 steering 追加到**末尾**，这条消息
            //   不会立刻被同一轮压缩吃掉；
            // * 请求在当时刻由 `ctx.messages` 复制，所以本步模型一定看得到它。
            //
            // 只追加、不重排：已发给模型的前缀逐字节不变（缓存命中的前提）。
            // 取走即落 `UserMessage` item 由映射层完成（`InboxSpliced` 事件）。
            if let Some(inbox) = &self.inbox {
                let claimed = inbox.claim_steering(ctx.scope.run_id).await;
                for message in claimed {
                    ctx.messages.push(Message::user(message.text.clone()));
                    ctx.emit(AgentEvent::InboxSpliced {
                        item_id: message.id,
                        kind: InboxKind::Steer,
                        disposition: InboxDisposition::Steered,
                        text: message.text,
                    });
                }
            }

            // ---- 步数预算软着陆：80% 时注入一次收尾提示 ----
            //
            // 只加一条 system 消息，不动工具面；模型有收尾机会，但硬上限仍然
            // 存在（到顶还是 StepLimit）。只触发一次，避免每步重复提醒。
            if !handoff_sent && handoff_at > 0 && step + 1 == handoff_at {
                handoff_sent = true;
                let text = format!(
                    "预算提醒：本回合最多 {} 步，已用 {} 步（约 80%）。请尽快收尾：\
                     优先完成当前目标、给出结论；不要开启新的长任务。",
                    self.max_steps, step
                );
                ctx.messages.push(Message::system(text));
                tracing::info!(
                    step,
                    max_steps = self.max_steps,
                    handoff_at,
                    "step budget 80% handoff injected"
                );
            }

            // ---- 工具面冻结：每步开始抓一次快照 ----
            //
            // 抄 Codex `session/turn.rs` 的 "Capture once so context, advertised tools,
            // and tool calls share one request view"：本步**广告**给模型的 `specs`、
            // **实际执行**用的 `tools`、以及 `before_tool` 里中间件看到的，必须是
            // 同一份快照的三个视图。分开读 registry 会让三者错位（广告了却执行不了，
            // 或没广告却能被调用）。
            //
            // 快照之前发生的注册/注销都算上，快照之后的（中间件、工具、子代理在
            // 本步内动的 registry）一律推迟到**下一步**生效。`specs` 已按名字排序，
            // 顺序稳定，不会每步抖动而打断 prompt 前缀缓存。
            let surface = self.tools.surface();

            let mut request = ModelRequest {
                system: None,
                messages: ctx.messages.clone(),
                tools: surface.specs().to_vec(),
                temperature: None,
                max_output_tokens: None,
            };

            match self.middlewares.before_model(ctx, &mut request).await {
                // 同 `before_turn`：调用级判定在这里没有意义。
                Flow::Continue | Flow::Refuse { .. } => {}
                Flow::Stop { reason } => return self.finish_stopped(ctx, reason, usage).await,
                Flow::Interrupt { reason, payload } => {
                    return self.finish_interrupted(ctx, reason, payload, usage).await;
                }
                Flow::Park { reason, payload } => {
                    return self.finish_parked(ctx, reason, payload, usage).await;
                }
            }

            // ---- 上下文压缩：默认只在回合边界跑，中途仅"不压会超窗"例外 ----
            //
            // 位置（T8b）：放在 `before_model` **之后**、请求定稿之前。压缩钩子要
            // 拿"本步最终请求的头部（system + tools）"去构造摘要请求——只有与真正
            // 发出去的请求逐字节相同，摘要调用才能命中服务端热前缀（只付指令 +
            // 输出）。放在中间件之前抓头，中间件一旦改写 system/tools 就会失配。
            //
            // 压缩改的是 `ctx.messages`；本步请求的消息必须跟着换（否则压缩白做）。
            // 钩子自己决定"要不要压"，失败/超时按约定返回 `None`，绝不让回合失败。
            //
            // 为什么回合内不再每步压：中途压缩会把**已经发过的前缀全部改写**，
            // 本回合后续每一步都按全价重算——比"压完这一轮多花一次"贵得多
            // （见 `docs/design/prefix-cache.md` C）。
            let mid_turn = step > 0;
            let compress_now = !mid_turn
                || self
                    .compression
                    .as_ref()
                    .is_some_and(|hook| hook.needs_overflow_compaction(&ctx.messages));
            let mut compressed_mid_turn = false;
            let mut compression_ran = false;
            if compress_now && let Some(compression) = &self.compression {
                let header = crate::compression::CompactionHeader {
                    system: request.system.clone(),
                    tools: request.tools.clone(),
                };
                if let Some(report) = compression.compress(&mut ctx.messages, &header).await {
                    compression_ran = true;
                    // 压缩后的消息才是本步真正发给模型的内容。
                    request.messages.clone_from(&ctx.messages);
                    // issue #229：摘要调用也是一次真实模型调用，必须单独记一条
                    // `model_usage` 并计入回合聚合值——否则按模型计价会漏掉它。
                    // 摘要复用主模型句柄（T8b），身份按主模型接线。
                    if let Some(summary_usage) = report.usage.clone() {
                        let mut call = summary_usage;
                        call.model_usage = vec![ModelUsage::from_usage(
                            &call,
                            self.primary_key(),
                            self.primary_provider.clone(),
                            self.usage_source.clone(),
                            self.usage_byok,
                        )];
                        usage.add(call);
                    }
                    if mid_turn {
                        compressed_mid_turn = true;
                        tracing::warn!(
                            step,
                            tokens_before = report.tokens_before,
                            tokens_after = report.tokens_after,
                            "回合中途压缩：已发前缀被改写，本步起开新请求序列"
                        );
                    }
                    ctx.emit(AgentEvent::ContextCompacted {
                        strategy: report.strategy,
                        tokens_before: report.tokens_before,
                        tokens_after: report.tokens_after,
                        dropped_turns: report.dropped_turns,
                        summary: report.summary,
                    });
                }
            }
            // ---- 前缀诊断（内容无关）：命中/分叉的证据 ----
            //
            // 抄 relay-aggregator 的 PrefixDiag / FoldSeam：只记 hash、条数、角色、
            // 字节数、第一次分叉的位置，**不带 prompt 正文**，因此可以常开。
            // 判据是"稳定前缀"= system + tools + 第一条临时消息之前的消息；
            // 临时消息（压缩摘要、技能清单…）必须**追加在稳定内容之后**。
            let diag = PrefixDiag::of(&request);
            if let Some(previous) = &previous_diag {
                let diff = previous.compare(&diag);
                tracing::debug!(
                    step,
                    stable_prefix_equal = diff.stable_prefix_equal,
                    system_diff = diff.system_diff,
                    tools_diff = diff.tools_diff,
                    first_diff_index = diff.first_diff_index,
                    first_diff_role = diff.first_diff_role,
                    first_diff_bytes = diff.first_diff_bytes,
                    second_diff_bytes = diff.second_diff_bytes,
                    shared_messages = diff.shared_messages,
                    "步间前缀诊断"
                );
            }
            if let Some(seam) = fold_seam.take() {
                let diff = seam.compare(&diag);
                // 折叠会改写历史；这里要看的是"折叠点之前的头有没有被动过"——
                // 若 first_diff_index 落在 first_ephemeral 之前，说明稳定前缀被重写了。
                tracing::info!(
                    step,
                    seam_step = seam.step,
                    stable_prefix_equal = diff.stable_prefix_equal,
                    first_diff_index = diff.first_diff_index,
                    first_diff_role = diff.first_diff_role,
                    "折叠接缝对比"
                );
            }
            tracing::debug!(step, "{}", diag.summary());
            // 本步刚压缩过：把**压缩后**的请求记为接缝，下一步比对一次。
            if compressed_mid_turn || (step == 0 && compression_ran) {
                fold_seam = Some(FoldSeam::new(diag.clone(), step));
            }
            previous_diag = Some(diag);

            // ---- series 判定：这一步的请求还能不能延续上一步的前缀 ----
            //
            // 对齐 DSH `dsh-agent-loop` 的三条规则：header（config/tools）只在变化时
            // 重写并显式标记新 series；同 series 的普通步骤 / 重试复用旧头；prompt
            // 变化走追加而不是重写头部。我们每次请求都发全量 prompt，判定等价于
            // "消息是不是上一步的前缀 + 追加" + "tools 是否逐字节相同" +
            // "system（独立字段与消息里的前导 system）是否逐字节相同"。
            let current_prefix = PrefixState::capture(&request);
            let series_reason = if step == 0 {
                // 初始序列：冷前缀是必然的，不记为"打断"。
                None
            } else if compressed_mid_turn {
                Some(SeriesReason::Compression)
            } else {
                previous_prefix
                    .as_ref()
                    .and_then(|previous| SeriesReason::detect(previous, &current_prefix))
            };
            if let Some(reason) = series_reason {
                series_id = series_id.saturating_add(1);
                tracing::debug!(
                    step,
                    series_id,
                    reason = reason.as_str(),
                    tools_len = request.tools.len(),
                    messages_len = request.messages.len(),
                    "请求序列开始"
                );
                ctx.emit(AgentEvent::RequestSeriesStarted {
                    series_id,
                    reason: reason.as_str().to_owned(),
                    step,
                });
            }
            previous_prefix = Some(current_prefix);

            // 流式调用：增量在回调里立刻变成事件，最终的 `response.text` 只作兜底。
            // 可重试错误在 `stream_with_retry` 里退避重试；已发增量则不再重试。
            //
            // 计时在引擎里做（不用 API 层的 stream metrics）：`model_ms` 会随
            // `usage` 持久化进 `runs.usage`，`GET /threads/{id}/usage` 的 tok/s
            // 读的就是这一份。口径是「模型调用的墙钟时间」，含重试与退避——
            // 退避也是这个回合为了等到模型响应实际花掉的时间。
            let model_started = Instant::now();
            let streamed = match self.stream_with_retry(ctx, &request, &mut usage).await {
                Ok(streamed) => streamed,
                Err(err) => {
                    tracing::warn!(step, error = %err, "模型调用失败，回合终止");
                    usage.model_ms = usage.model_ms.saturating_add(elapsed_ms(model_started));
                    log_turn_usage(&usage);
                    // issue #122：瞬时类失败（网络 / 429 / 5xx）在 `RunFinished`
                    // 之前发一条 `retry`，客户端据此自动重试；不可重试的失败
                    // （模型拒绝 / 上下文超长）不发，免得客户端重复烧钱。
                    if err.is_retryable() {
                        ctx.emit(AgentEvent::Retry {
                            error_type: "upstream_error".to_owned(),
                            message: err.to_string(),
                            auto_retry: true,
                            retry_count: 1,
                            max_retries: DEFAULT_AUTO_RETRY_MAX,
                        });
                    }
                    ctx.emit(AgentEvent::RunFinished {
                        status: AgentStatus::Failed,
                        error: Some(err.to_string()),
                        usage: usage.clone(),
                    });
                    self.middlewares.after_turn(ctx).await;
                    return Err(EngineError::Model(err));
                }
            };
            usage.model_ms = usage.model_ms.saturating_add(elapsed_ms(model_started));
            let StreamedResponse {
                response,
                text: streamed_text,
                reasoning: streamed_reasoning,
                model_key,
                provider,
            } = streamed;
            let mut response = response;

            // ---- 每步缓存指标：定位"哪一步掉了命中率"的唯一证据 ----
            //
            // `input_tokens` / `cache_read_tokens` 来自 provider 上报（DeepSeek 的
            // `prompt_cache_hit_tokens`）；`hit_ratio = cache_read / input`。
            // `tools_len` / `messages_len` 与本步请求同源，series 事件给出归因。
            log_step_usage(
                step,
                &response.usage,
                request.tools.len(),
                request.messages.len(),
            );
            // 一次成功响应 = 模型循环走了一步。重试不另计步：那还是同一「步」。
            usage.steps = usage.steps.saturating_add(1);
            let had_streamed_reasoning = !streamed_reasoning.is_empty();
            if response.text.is_none() && !streamed_text.is_empty() {
                response.text = Some(streamed_text);
            }
            if response.reasoning.is_none() && !streamed_reasoning.is_empty() {
                response.reasoning = Some(streamed_reasoning);
            }
            // 适配器只给了完整 reason（没流式）时补一条，避免前端看不到。
            if !had_streamed_reasoning && let Some(reasoning) = response.reasoning.clone() {
                ctx.emit(AgentEvent::Reasoning { text: reasoning });
            }
            // provider 不透明内容（Anthropic thinking + signature）是**下一轮请求**
            // 的必填字节：既挂在本步的 assistant 消息上（同一回合的后续步骤直接用），
            // 也发一条内部事件落成 item（跨回合 / 审批续跑时由历史投影恢复）。
            if !response.opaque.is_empty() {
                ctx.emit(AgentEvent::ProviderOpaque {
                    blocks: response.opaque.clone(),
                });
            }

            let tool_calls = response.tool_calls.clone();
            // 审批中间件要看到"本步全部调用"：同一次响应里需要审批的多个调用
            // 因此能进**同一个**中断，而不是一个个弹（见 `ApprovalGate`）。
            ctx.set_step_tool_calls(tool_calls.clone());
            let mut assistant = Message::assistant(
                response.text.clone().unwrap_or_default(),
                tool_calls.clone(),
            )
            .with_opaque(response.opaque.clone());
            // 本步的推理跟着这条 assistant 走：下一步的请求以工具结果结尾，
            // 思考模式要求这条消息带上 `reasoning_content`（见 `Message::with_reasoning`）。
            if let Some(reasoning) = &response.reasoning {
                assistant = assistant.with_reasoning(reasoning.clone());
            }
            ctx.messages.push(assistant);

            let flow = self.middlewares.after_model(ctx, &mut response).await;
            // 在 `after_model` **之后**汇总：中间件可能往 response.usage 里补
            // 引擎看不到的观察值（例如 `ImageCapture` 的图片数量/字节数），
            // 提前 add 会把它们丢掉。先汇总再处理 Stop/Interrupt，保证这些
            // 终态的 usage 也包含本步。
            //
            // issue #229：每次成功响应都切一条 `model_usage`，模型 / provider /
            // 来源来自**真正接住这次调用**的候选；降级前后分别保留，不按模型合并。
            let mut step_usage = response.usage.clone();
            step_usage.model_usage = vec![ModelUsage::from_usage(
                &step_usage,
                model_key,
                provider,
                self.usage_source.clone(),
                self.usage_byok,
            )];
            usage.add(step_usage);
            match flow {
                // 同 `before_turn`：调用级判定在这里没有意义。
                Flow::Continue | Flow::Refuse { .. } => {}
                Flow::Stop { reason } => return self.finish_stopped(ctx, reason, usage).await,
                Flow::Interrupt { reason, payload } => {
                    return self.finish_interrupted(ctx, reason, payload, usage).await;
                }
                Flow::Park { reason, payload } => {
                    return self.finish_parked(ctx, reason, payload, usage).await;
                }
            }

            if tool_calls.is_empty() {
                let text = response.text.clone().unwrap_or_default();
                log_turn_usage(&usage);
                // 回合边界：正常完成才取一条 queued prompt（取到=要开新回合）。
                self.claim_boundary_queued(ctx).await;
                ctx.emit(AgentEvent::RunFinished {
                    status: AgentStatus::Completed,
                    error: None,
                    usage: usage.clone(),
                });
                self.middlewares.after_turn(ctx).await;
                return Ok(EngineOutcome::Completed { text, usage });
            }

            // ---- 工具调度：读写锁闸门（抄 Codex `tools/parallel.rs`）----
            //
            // 每个调用 spawn 一个 task：声明支持并行的拿读锁（可并发），
            // 其余的拿写锁（串行，且与并发批互斥）。三条不变量：
            // 1. `before_tool`（审批）**仍然串行、按调用顺序**执行——不能并发弹多个审批框；
            // 2. `ToolCallStarted` / 工具捎带事件 / `ToolCallFinished` 按**原始调用顺序**发，
            //    不在 task 完成时就地发，否则重放（SSE 重连、事件落库）会不稳定；
            // 3. 取消时 abort 所有未完成 task，并且整回合只发一次终态事件；
            // 4. **写锁在调度侧（本循环）按调用顺序获取**，不是在 task 内部——否则串行工具
            //    之间的先后取决于 tokio 任务调度，`spawn_agent` 后紧跟 `wait_agent` 这类
            //    有顺序语义的组合会偶发"未知子代理"。
            //
            // 不引入新依赖：用 `tokio::spawn` + `RwLock` + `VecDeque`，按原始顺序 await。
            let gate = Arc::new(RwLock::new(()));
            let mut dispatched: VecDeque<DispatchedTool> =
                VecDeque::with_capacity(tool_calls.len());

            for call in tool_calls {
                if let Some(reason) = self.cancelled_reason() {
                    abort_all(&dispatched);
                    return self
                        .finish_cancelled(ctx, format!("已取消（{}）", reason.as_str()), usage)
                        .await;
                }

                // 工具执行前：审批 / 限流 / 工具面校验。串行、按序。
                // 中间件拿到的是**本步**的快照，而不是可能已被改动的 registry。
                match self.middlewares.before_tool(ctx, &call, &surface).await {
                    Flow::Continue => {}
                    Flow::Stop { reason } => {
                        abort_all(&dispatched);
                        return self.finish_stopped(ctx, reason, usage).await;
                    }
                    Flow::Interrupt { reason, payload } => {
                        abort_all(&dispatched);
                        return self.finish_interrupted(ctx, reason, payload, usage).await;
                    }
                    // park：**不派发**这个工具（所以没有 ToolCallStarted /
                    // tool_result item）。依赖关系由中间件在返回前持久化，
                    // 续跑回合用 `ResumeCall::completed` 补结果。
                    Flow::Park { reason, payload } => {
                        abort_all(&dispatched);
                        return self.finish_parked(ctx, reason, payload, usage).await;
                    }
                    // 拒绝**这一次**调用（issue #189 重复调用守卫）：不派发、
                    // 不拿闸门锁，但仍然进 `dispatched` 队列——这样
                    // `ToolCallStarted` / `ToolCallFinished` 与其它调用一样按
                    // **原始顺序**发，历史里这一对是完整的，模型下一步也看得到
                    // 拒绝理由（作为失败结果）。守卫自己不做 IO，用现成的
                    // `ToolError` 形状收口，不另开一条"合成结果"的旁路。
                    Flow::Refuse { reason } => {
                        let refused: Result<ToolRun, ToolError> = Err(ToolError::coded(
                            crate::hygiene::REPEAT_CALL_REFUSED,
                            reason,
                        ));
                        // 已经得出的结果，不需要真的开一个 task；用一个立即完成的
                        // future 保持"结果只能从 handle 里取"的形状。
                        let handle = tokio::spawn(async move { refused });
                        dispatched.push_back(DispatchedTool { call, handle });
                        continue;
                    }
                }

                // 只查快照：本步没有的工具就报错（回合继续），**不回退**到 registry。
                let tool = surface.get(&call.name).cloned();
                let parallel = surface.supports_parallel(&call.name);
                let tool_ctx = ToolCtx {
                    thread_id: ctx.scope.thread_id,
                    run_id: ctx.scope.run_id,
                    call_id: call.id.clone(),
                    turn_id: ctx.scope.turn_id,
                    preapproved: false,
                };
                let name = call.name.clone();
                let args = call.args.clone();
                let timeout = self.tool_timeout;
                let telemetry = self.telemetry.clone();
                let evictor = self.large_result_evictor.clone();

                // 关键：permit 在**调度侧**按调用顺序获取，再移进 task。
                // 这样串行工具的先后由本循环决定，而不是由 tokio 的任务调度决定。
                let gate_for_acquire = Arc::clone(&gate);
                let acquire = async move {
                    if parallel {
                        GatePermit::Read(gate_for_acquire.read_owned().await)
                    } else {
                        GatePermit::Write(gate_for_acquire.write_owned().await)
                    }
                };
                let permit = if self.cancellation.is_some() {
                    tokio::select! {
                        permit = acquire => permit,
                        () = self.wait_cancelled() => {
                            abort_all(&dispatched);
                            return self
                                .finish_cancelled(
                                    ctx,
                                    format!("已取消（{}）", self.cancel_reason_str()),
                                    usage,
                                )
                                .await;
                        }
                    }
                } else {
                    acquire.await
                };

                // `tokio::spawn` 会切断 tracing 上下文：整个 future 用
                // `.in_current_span()` 继承本步的 `run` span，`tool.call` 才能
                // 成为 `run` 的子 span（工具 / 沙箱日志也沿这条父级关联回合）。
                let handle = tokio::spawn(
                    async move {
                        let _permit = permit;
                        execute_tool(tool, name, &tool_ctx, args, timeout, &telemetry, evictor)
                            .await
                    }
                    .in_current_span(),
                );
                dispatched.push_back(DispatchedTool { call, handle });
            }

            // 按原始顺序收结果：事件顺序与调用顺序一致，与 task 完成顺序无关。
            while let Some(DispatchedTool { call, handle }) = dispatched.pop_front() {
                if let Some(reason) = self.cancelled_reason() {
                    handle.abort();
                    abort_all(&dispatched);
                    return self
                        .finish_cancelled(ctx, format!("已取消（{}）", reason.as_str()), usage)
                        .await;
                }

                ctx.emit(AgentEvent::ToolCallStarted {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    args: call.args.clone(),
                });

                let joined = if self.cancellation.is_some() {
                    let mut handle = handle;
                    tokio::select! {
                        joined = &mut handle => Some(joined),
                        () = self.wait_cancelled() => {
                            handle.abort();
                            None
                        }
                    }
                } else {
                    Some(handle.await)
                };
                let Some(joined) = joined else {
                    // 这个调用**已经发过 `ToolCallStarted`**，结果却被取消吞掉了。
                    // 只截断实时 UI 不够：`ToolCallStarted` 也落库成 item，下一回合
                    // 投影会得到"assistant.tool_calls 后面没有 tool 消息"的历史，
                    // OpenAI 兼容接口直接 400（用户点过一次停止就发不出下一句）。
                    // 所以在终态事件**之前**补一条合成的 `ToolResult`，让 item 顺序
                    // 固定为 tool_call → tool_result → RunFinished。
                    //
                    // 只补这一条：队列里其余调用还没发过 `ToolCallStarted`，没有
                    // item，也就不会悬挂（它们只在本轮内存上下文里被 abort）。
                    abort_all(&dispatched);
                    let reason = self.cancelled_reason().map_or_else(
                        || "已取消".to_owned(),
                        |reason| format!("已取消（{}）", reason.as_str()),
                    );
                    Self::synthesize_cancelled_result(ctx, &call, &reason);
                    return self.finish_cancelled(ctx, reason, usage).await;
                };

                let result = match joined {
                    Ok(result) => result,
                    Err(join_err) => {
                        Err(ToolError::Failed(format!("工具任务异常结束: {join_err}")))
                    }
                };

                match result {
                    Ok(ToolRun {
                        mut output,
                        provenance,
                    }) => {
                        // 工具成功之后、结果进历史之前跑 `after_tool`：中间件可以
                        // 往 `output` 里追加一段回给模型的内容（例如 verify 的编译
                        // 检查结果），事件与 `tool_result` 用的都是追加后的版本。
                        let after_flow = self
                            .middlewares
                            .after_tool(ctx, &call.id, &mut output)
                            .await;
                        // 工具捎带的事件（计划更新等）先发，再发来源，最后发结果。
                        for event in output.events.clone() {
                            ctx.emit(event);
                        }
                        if !provenance.is_empty() {
                            ctx.emit(AgentEvent::Provenance {
                                records: provenance,
                            });
                        }
                        ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                            call_id: call.id.clone(),
                            ok: true,
                            preview: output.preview.clone(),
                            artifact: output.artifact.clone(),
                        }));
                        ctx.messages.push(Message::tool_result(
                            call.id.clone(),
                            output.content.clone(),
                        ));
                        match after_flow {
                            // 结果已经产生，没有"这一次调用"可拒绝（见 `Flow::Refuse`）。
                            Flow::Continue | Flow::Refuse { .. } => {}
                            Flow::Stop { reason } => {
                                abort_all(&dispatched);
                                return self.finish_stopped(ctx, reason, usage).await;
                            }
                            Flow::Interrupt { reason, payload } => {
                                abort_all(&dispatched);
                                return self.finish_interrupted(ctx, reason, payload, usage).await;
                            }
                            Flow::Park { reason, payload } => {
                                abort_all(&dispatched);
                                return self.finish_parked(ctx, reason, payload, usage).await;
                            }
                        }
                    }
                    Err(err) => {
                        ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                            call_id: call.id.clone(),
                            ok: false,
                            preview: err.to_string(),
                            artifact: None,
                        }));
                        // 工具失败不终止回合：作为结果回给模型。
                        ctx.messages.push(Message::tool_result(
                            call.id.clone(),
                            format!("ERROR: {err}"),
                        ));
                    }
                }
            }
        }

        log_turn_usage(&usage);
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Failed,
            error: Some("step limit".to_owned()),
            usage: usage.clone(),
        });
        self.middlewares.after_turn(ctx).await;
        Err(EngineError::StepLimit(self.max_steps))
    }

    /// 一步模型调用的完整链路：主模型 → 降级链，每跳各有自己的退避重试预算。
    ///
    /// **硬约束**（与引入降级前一致）：本次尝试一旦已经通过 sink 发出任何增量
    /// （`TextDelta` / `Reasoning`），就不再重试、**也不再换模型**——换模型会把两个
    /// 模型的半句话拼在一起。已发增量时直接按失败收尾。
    ///
    /// 只有重试也救不回来的**可重试**失败才降级（429 / 5xx / 网络 / 超时）。
    /// `Refused` / `ContextOverflow` / `Config` 换模型也是同一段上下文或同一个
    /// 配置错误，只会重复烧钱，所以直接失败。
    ///
    /// 整条链都失败时返回**最后一跳**的错误：`Retry` 帧与 `RunFinished{Failed}`
    /// 的语义因此与降级引入前逐字一致（终态只由这一条决定）。
    async fn stream_with_retry(
        &self,
        ctx: &mut TurnCtx<'_>,
        request: &ModelRequest,
        usage: &mut Usage,
    ) -> Result<StreamedResponse, ModelError> {
        // 候选表按"主模型在前、降级链按清单顺序"展开。key 用目录 key（观测口径），
        // span / 指标 label 仍用 `Model::label()` 的 provider model_id。
        let mut candidates: Vec<Candidate<'_>> = Vec::with_capacity(1 + self.fallbacks.len());
        candidates.push(Candidate {
            model: &self.model,
            key: self.primary_key(),
            provider: self.primary_provider.as_deref(),
        });
        for fallback in &self.fallbacks {
            candidates.push(Candidate {
                model: &fallback.model,
                key: fallback.key.clone(),
                provider: Some(fallback.provider.as_str()),
            });
        }
        for (index, candidate) in candidates.iter().enumerate() {
            let key = &candidate.key;
            match self
                .stream_model_with_retry(ctx, request, candidate.model)
                .await
            {
                Ok(mut streamed) => {
                    // 观测（issue #187）：本回合实际服务的模型 = 最后一步接住的那个。
                    usage.model = Some(key.clone());
                    // issue #229：把这次成功响应的身份带回主循环，按模型记账。
                    streamed.model_key.clone_from(key);
                    streamed.provider = candidate.provider.map(str::to_owned);
                    return Ok(streamed);
                }
                Err(failure) => {
                    // 用户已经点了停止：不要再向上游发下一个请求（那只会白烧一次调用，
                    // 而且降级帧会让前端以为回合还在推进）。
                    let degradable = failure.error.is_retryable()
                        && !failure.emitted_delta
                        && self.cancelled_reason().is_none();
                    match candidates.get(index + 1).filter(|_| degradable) {
                        Some(next) => {
                            let next_key = &next.key;
                            let next_provider = &next.provider;
                            usage.fallbacks = usage.fallbacks.saturating_add(1);
                            self.telemetry.model_fallback(key, next_key);
                            tracing::warn!(
                                step = ctx.step,
                                from = %key,
                                to = %next_key,
                                attempts = failure.attempts,
                                error = %failure.error,
                                "模型失败且可降级，切到链上的下一个模型"
                            );
                            ctx.emit(AgentEvent::ModelFallback {
                                from_model: key.clone(),
                                to_model: next_key.clone(),
                                from_is_primary: index == 0,
                                error: failure.error.to_string(),
                                attempts_on_from: failure.attempts,
                                to_provider: (*next_provider).map(str::to_owned),
                            });
                        }
                        None => return Err(failure.error),
                    }
                }
            }
        }
        // 候选表至少有一条（主模型），循环里一定会 return；这只是给编译器的兜底。
        Err(ModelError::Config("模型降级链为空".to_owned()))
    }

    /// 在**一个**模型上采样，带可重试错误的指数退避。
    ///
    /// 失败时把"这一跳试了几次 / 是否已吐增量"带给调用方：那两项决定能不能
    /// 降级（吐过增量就不能换模型，前端会把两段半句话拼在一起）。
    async fn stream_model_with_retry(
        &self,
        ctx: &mut TurnCtx<'_>,
        request: &ModelRequest,
        model: &Arc<dyn Model>,
    ) -> Result<StreamedResponse, AttemptFailure> {
        // span / 指标的 label 只取 provider 的 model_id（低基数），不是目录 key。
        let label = model.label().unwrap_or("unknown").to_owned();
        let mut attempt: u32 = 0;
        loop {
            let mut streamed_text = String::new();
            let mut streamed_reasoning = String::new();
            // 推理增量先攒起来：`AgentEvent::Reasoning` 在投影层是**一次性快照**
            // （一个事件 = 一个 item）。按 chunk 发会把一步的思考拆成几十条
            // "Thought for <1s"，所以这里只在"正文要开始了"或"流结束"时发一次。
            let mut pending_reasoning = String::new();
            let mut emitted_delta = false;

            // `model.call` span：一次**尝试**一个 span（重试是新的上游请求），
            // 与 `run`（API 层）/ `tool.call` 嵌套。字段只有有限取值：
            // `model` 是 provider 的 model_id，`attempt` 是递增序号。
            let result = {
                let span = tracing::info_span!("model.call", model = %label, attempt = attempt);
                let mut sink = |piece: StreamPiece| {
                    emitted_delta = true;
                    match piece {
                        StreamPiece::Text(text) => {
                            // 正文开始 = 思考结束：把攒好的推理发一条，顺序才不会倒。
                            if !pending_reasoning.is_empty() {
                                ctx.emit(AgentEvent::Reasoning {
                                    text: std::mem::take(&mut pending_reasoning),
                                });
                            }
                            streamed_text.push_str(&text);
                            ctx.emit(AgentEvent::TextDelta { text });
                        }
                        StreamPiece::Reasoning(text) => {
                            streamed_reasoning.push_str(&text);
                            pending_reasoning.push_str(&text);
                        }
                    }
                };
                model.stream(request, &mut sink).instrument(span).await
            };

            match result {
                Ok(response) => {
                    // 整步只有推理、没有正文（例如纯工具调用步）：在这里补发。
                    if !pending_reasoning.is_empty() {
                        ctx.emit(AgentEvent::Reasoning {
                            text: std::mem::take(&mut pending_reasoning),
                        });
                    }
                    return Ok(StreamedResponse {
                        response,
                        text: streamed_text,
                        reasoning: streamed_reasoning,
                        model_key: String::new(),
                        provider: None,
                    });
                }
                Err(err) => {
                    let retryable = err.is_retryable();
                    let attempts = attempt.saturating_add(1);
                    if !retryable || emitted_delta || attempt >= self.max_model_retries {
                        tracing::warn!(
                            attempts,
                            retryable,
                            emitted_delta,
                            error = %err,
                            "模型调用失败，不再重试"
                        );
                        return Err(AttemptFailure {
                            error: err,
                            emitted_delta,
                            attempts,
                        });
                    }

                    let delay = retry_delay(self.retry_base_delay, attempt);
                    // `reason` 只取 [`ModelError::retry_reason`] 的有限集合，
                    // 不是错误原文（后者是上游自由文本，不能当 label）。
                    self.telemetry.model_retry(&label, err.retry_reason());
                    tracing::warn!(
                        attempts,
                        error = %err,
                        backoff_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        "模型调用失败，退避后重试"
                    );
                    tokio::time::sleep(delay).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }

    /// 等待取消信号。
    ///
    /// `Cancellation` 只有同步查询，所以这里按 `CANCEL_POLL_INTERVAL` 轮询；
    /// 只在真的配置了取消时才会走到（`run` 里的分支）。
    async fn wait_cancelled(&self) {
        loop {
            if self.cancelled_reason().is_some() {
                return;
            }
            tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
        }
    }

    async fn finish_stopped(
        &self,
        ctx: &mut TurnCtx<'_>,
        reason: String,
        usage: Usage,
    ) -> Result<EngineOutcome, EngineError> {
        log_turn_usage(&usage);
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Cancelled,
            error: None,
            usage: usage.clone(),
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Stopped { reason, usage })
    }

    async fn finish_cancelled(
        &self,
        ctx: &mut TurnCtx<'_>,
        reason: String,
        usage: Usage,
    ) -> Result<EngineOutcome, EngineError> {
        log_turn_usage(&usage);
        // 外部取消（含 interrupt）也是回合边界：已排队的消息要能继续跑。
        // `finish_stopped` 刻意不这么做——那是中间件主动 Stop（预算 / 策略），
        // 自动开新回合会绕过它变成无限循环。
        self.claim_boundary_queued(ctx).await;
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Cancelled,
            error: None,
            usage: usage.clone(),
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Stopped { reason, usage })
    }

    async fn finish_interrupted(
        &self,
        ctx: &mut TurnCtx<'_>,
        reason: String,
        payload: serde_json::Value,
        usage: Usage,
    ) -> Result<EngineOutcome, EngineError> {
        ctx.emit(AgentEvent::Interrupted {
            reason: reason.clone(),
            payload: payload.clone(),
        });
        log_turn_usage(&usage);
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Interrupted,
            error: None,
            usage: usage.clone(),
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Interrupted {
            reason,
            payload,
            usage,
        })
    }

    /// 挂起收尾：**不**发 `Interrupted` 事件。
    ///
    /// `Interrupted` 在映射层会被渲染成一张审批 / 打断卡片，park 不是等用户，
    /// 发出去只会让前端弹一个没人能答的框。终态仍用 `Interrupted`
    /// （`runs.status` 与 `turn_completed` 的既有取值不变），真正的
    /// "在等谁"在 `run_waits` 行里，续跑由唤醒方负责。
    async fn finish_parked(
        &self,
        ctx: &mut TurnCtx<'_>,
        reason: String,
        payload: serde_json::Value,
        usage: Usage,
    ) -> Result<EngineOutcome, EngineError> {
        log_turn_usage(&usage);
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Interrupted,
            error: None,
            usage: usage.clone(),
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Parked {
            reason,
            payload,
            usage,
        })
    }

    /// 续跑开头：把**审批已结算**的调用物化进历史（`ToolCall` + `ToolResult` 成对）。
    ///
    /// 返回 `Some(outcome)` = 提前收尾（被取消）；`None` = 正常进入模型循环。
    ///
    /// 两条刻意的不变量：
    /// 1. **不经过 `before_tool`**：审批刚答完，再问一次就是死循环；
    /// 2. 每个调用都先 `ToolCallStarted` 再 `ToolCallFinished`（执行 / 拒绝 /
    ///    不在工具面 / 被取消都算），所以`project()` 里不会出现悬挂的 tool_call。
    async fn run_resume_calls(
        &self,
        ctx: &mut TurnCtx<'_>,
        usage: Usage,
    ) -> Result<Option<EngineOutcome>, EngineError> {
        let calls: Vec<ToolCall> = self
            .resume_calls
            .iter()
            .map(|resume| resume.call.clone())
            .collect();
        // 与 `roostbot_history::project` 同一条合并规则：紧邻的空 `tool_calls` assistant
        // 吸收这些调用。否则实时上下文与下一回合的投影会差一条消息（前缀分叉）。
        let merge_into_last = ctx.messages.last().is_some_and(|message| {
            message.role == Role::Assistant && message.tool_calls.is_empty()
        });
        if merge_into_last {
            if let Some(last) = ctx.messages.last_mut() {
                last.tool_calls.extend(calls);
                // 合并进"已经说过话"的那条 assistant：推理可能还没挂（历史投影
                // 会带，旧数据不带），缺了就补上，避免下游 400。
                if last.reasoning.is_none()
                    && let Some(reasoning) = &self.resume_reasoning
                {
                    last.reasoning = Some(reasoning.clone());
                }
            }
        } else {
            let mut assistant = Message::assistant(String::new(), calls);
            if let Some(reasoning) = &self.resume_reasoning {
                assistant = assistant.with_reasoning(reasoning.clone());
            }
            ctx.messages.push(assistant);
        }

        let surface = self.tools.surface();
        for resume in &self.resume_calls {
            if let Some(reason) = self.cancelled_reason() {
                // 还没发过 `ToolCallStarted` 的调用没有 item，不需要补结果。
                let reason = format!("已取消（{}）", reason.as_str());
                return self.finish_cancelled(ctx, reason, usage).await.map(Some);
            }

            let call = &resume.call;
            ctx.emit(AgentEvent::ToolCallStarted {
                call_id: call.id.clone(),
                name: call.name.clone(),
                args: call.args.clone(),
            });

            // 用户拒绝：**不执行**，失败结果就是拒绝理由（preview 原样，
            // 不带 "工具执行失败:" 前缀——那句话是给真正的失败用的）。
            if let Some(reason) = &resume.denied {
                ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                    call_id: call.id.clone(),
                    ok: false,
                    preview: reason.clone(),
                    artifact: None,
                }));
                ctx.messages.push(Message::tool_result(
                    call.id.clone(),
                    format!("ERROR: {reason}"),
                ));
                continue;
            }

            // park 唤醒：结果已经确定（子代理终态 / 等待超时），**不执行**工具。
            //
            // `ToolCallStarted` 照发：park 发生在 `before_tool`、派发之前，
            // 所以原 run 的历史里没有这条调用；续跑回合补上成对的
            // tool_call + tool_result（与审批续跑同一形状）。
            if let Some(completed) = &resume.completed {
                ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                    call_id: call.id.clone(),
                    ok: completed.ok,
                    preview: completed.preview.clone(),
                    artifact: completed.artifact.clone(),
                }));
                let content = if completed.ok {
                    completed.content.clone()
                } else {
                    format!("ERROR: {}", completed.content)
                };
                ctx.messages
                    .push(Message::tool_result(call.id.clone(), content));
                continue;
            }

            let tool_ctx = ToolCtx {
                thread_id: ctx.scope.thread_id,
                run_id: ctx.scope.run_id,
                call_id: call.id.clone(),
                turn_id: ctx.scope.turn_id,
                preapproved: true,
            };
            let executing = execute_tool(
                surface.get(&call.name).cloned(),
                call.name.clone(),
                &tool_ctx,
                call.args.clone(),
                self.tool_timeout,
                &self.telemetry,
                self.large_result_evictor.clone(),
            );
            let joined = if self.cancellation.is_some() {
                tokio::select! {
                    result = executing => Some(result),
                    () = self.wait_cancelled() => None,
                }
            } else {
                Some(executing.await)
            };
            let Some(result) = joined else {
                // 结果被取消吞掉了：先补这条合成的结果，再收尾（与主循环同口径）。
                let reason = self.cancelled_reason().map_or_else(
                    || "已取消".to_owned(),
                    |reason| format!("已取消（{}）", reason.as_str()),
                );
                Self::synthesize_cancelled_result(ctx, call, &reason);
                return self.finish_cancelled(ctx, reason, usage).await.map(Some);
            };

            match result {
                Ok(ToolRun { output, provenance }) => {
                    for event in output.events.clone() {
                        ctx.emit(event);
                    }
                    if !provenance.is_empty() {
                        ctx.emit(AgentEvent::Provenance {
                            records: provenance,
                        });
                    }
                    ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                        call_id: call.id.clone(),
                        ok: true,
                        preview: output.preview.clone(),
                        artifact: output.artifact.clone(),
                    }));
                    ctx.messages.push(Message::tool_result(
                        call.id.clone(),
                        output.content.clone(),
                    ));
                }
                Err(err) => {
                    // 失败（含"不在工具面内"/被拒绝）不终止回合：作为结果回给模型。
                    ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                        call_id: call.id.clone(),
                        ok: false,
                        preview: err.to_string(),
                        artifact: None,
                    }));
                    ctx.messages.push(Message::tool_result(
                        call.id.clone(),
                        format!("ERROR: {err}"),
                    ));
                }
            }
        }
        Ok(None)
    }

    /// 给"已发 `ToolCallStarted`、结果被中止吞掉"的调用补一条**合成结果**。
    ///
    /// 不变量：每个 `ToolCallStarted` 最终都要有一条 `ToolCallFinished`（→ 一条
    /// `ItemKind::ToolResult`），取消也不能例外。否则 items 里会留下悬挂的
    /// `ToolCall`，`roostbot_history::project` 只能兜底跳过它——投影出来的历史
    /// 会"少一次工具调用"，而更旧的悬挂数据则会让请求直接 400。
    ///
    /// `preview` 带上原因（`user` / `timeout` / `shutdown`），让模型下一轮知道
    /// "不是工具失败，是回合被停掉了"，不要自动重试同一个危险动作。
    fn synthesize_cancelled_result(ctx: &mut TurnCtx<'_>, call: &ToolCall, reason: &str) {
        ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
            call_id: call.id.clone(),
            ok: false,
            preview: reason.to_owned(),
            artifact: None,
        }));
        // 同步本轮内存上下文，形状与正常失败路径一致（`ERROR:` 前缀由投影/
        // provider 层统一加）。跨回合的真相仍是 items。
        ctx.messages.push(Message::tool_result(
            call.id.clone(),
            format!("ERROR: {reason}"),
        ));
    }
}

impl Engine {
    /// 回合边界：取一条 queued prompt 放进 `TurnCtx`，并让映射层把
    /// `turn_completed.next_turn_queued` 置真。
    ///
    /// 只在这里（以及正常完成处）调用；失败 / 中间件 Stop / 审批插断不排队。
    async fn claim_boundary_queued(&self, ctx: &mut TurnCtx<'_>) {
        let Some(inbox) = &self.inbox else {
            return;
        };
        let Some(next) = inbox.claim_next_queued(ctx.scope.thread_id).await else {
            return;
        };
        ctx.emit(AgentEvent::InboxSpliced {
            item_id: next.id,
            kind: next.kind,
            disposition: InboxDisposition::Claimed,
            // 正文由新回合的起跑方落成它自己的 user item；这里不重复。
            text: String::new(),
        });
        ctx.set_next_turn(next);
    }
}

/// 降级链上的一个候选模型（issue #187）。
///
/// `key` 是目录（`models.json`）里的模型 key：它进 `model_fallback` 事件与
/// `Usage.model`。`Model::label()` 给的是 provider 的 `model_id`，继续只做
/// span / 指标 label——两套标识各有用途，不要混用。
#[derive(Clone, Debug)]
pub struct FallbackModel {
    pub model: Arc<dyn Model>,
    /// 目录 key。
    pub key: String,
    /// provider 名（`model_fallback.to_provider`，前端据此显示"谁付钱"）。
    pub provider: String,
}

/// `stream_with_retry` 内部展开的候选表的一行（主模型 or 降级链的一跳）。
struct Candidate<'a> {
    model: &'a Arc<dyn Model>,
    /// 目录 key（`model_fallback` / `Usage.model` 的取值）。
    key: String,
    /// 这一跳的 provider（只有降级候选有；`model_fallback.to_provider` 用）。
    provider: Option<&'a str>,
}

/// 一跳候选的失败：错误本身 + "能不能换下一个模型" 需要的两项事实。
struct AttemptFailure {
    error: ModelError,
    /// 本次尝试是否已经向前端发出过增量（发过就不能再换模型）。
    emitted_delta: bool,
    /// 在这一跳上尝试了几次（含首次）。
    attempts: u32,
}

/// 一次成功采样的结果：响应 + 已经通过 sink 发出的增量。
struct StreamedResponse {
    response: crate::model::ModelResponse,
    text: String,
    reasoning: String,
    /// 实际服务的目录 key（issue #229）：由 `stream_with_retry` 在成功时填。
    model_key: String,
    /// 实际服务的 provider（issue #229）：主模型来自 `with_model_provider`，
    /// 降级候选来自 `FallbackModel::provider`。
    provider: Option<String>,
}

/// 已经 spawn、等待按序收货的工具调用。
struct DispatchedTool {
    call: ToolCall,
    handle: JoinHandle<Result<ToolRun, ToolError>>,
}

/// 一次成功工具调用的结果 + 运行层收集到的来源（issue #325）。
///
/// 来源在**逐出大结果之前**从完整输出里算出来，所以 `result_sha256` / 摘要
/// 描述的是工具真正返回的内容，而不是被替换后的占位文本。
struct ToolRun {
    output: ToolOutput,
    provenance: Vec<crate::event::ProvenanceRecord>,
}

/// 中止还没收尾的工具 task（取消 / 提前收尾时用）。
fn abort_all(dispatched: &VecDeque<DispatchedTool>) {
    for dispatched in dispatched {
        dispatched.handle.abort();
    }
}

/// 在闸门内真正跑一个工具：工具面外的调用与超时都在这里收口。
///
/// 这里是引擎调工具的**唯一出口**，也是 `tool.call` span 与工具指标的**唯一**
/// 打点处：每次调用都落 `tool_calls_total{tool,ok}` 与 `tool_duration_seconds{tool}`；
/// `ToolError::Timeout` 额外落 `tool_timeouts_total{tool}`。`tool` label 取
/// **注册名**（工具面外的调用记 `unknown`），因为指标 label 不能来自模型自由文本。
async fn execute_tool(
    tool: Option<Arc<dyn Tool>>,
    name: String,
    ctx: &ToolCtx,
    args: serde_json::Value,
    timeout: Duration,
    telemetry: &Telemetry,
    evictor: Option<Arc<dyn crate::hygiene::LargeResultEvictor>>,
) -> Result<ToolRun, ToolError> {
    // 真工具走注册名（低基数）；工具面外的调用记 `unknown`，不把模型给的
    // 任意字符串写进 span/metric label。
    let label = tool.as_ref().map_or("unknown", |_| name.as_str());
    // MCP 直接工具要按原始 server 名归属来源；`mcp_server_name` 在工具被
    // move 进 future 之前取，之后只剩线上名（已规范化）。
    let mcp_server = tool
        .as_ref()
        .and_then(|tool| tool.mcp_server_name())
        .map(str::to_owned);
    // 来源收集需要参数；工具会消费 `args`，先留一份（web_search 只用于指纹 +
    // 回显 query，MCP 只用于指纹）。
    let provenance_args = args.clone();
    let span = tracing::info_span!("tool.call", tool = %label);
    let started = Instant::now();
    let result = execute_tool_inner(tool, &name, ctx, args, timeout)
        .instrument(span)
        .await;
    // 来源在逐出之前从完整输出里算；大结果逐出（issue #189）在**唯一**的工具
    // 出口动手，所以主循环与续跑两条路径口径一致。只看成功结果——失败结果本身
    // 就是一句话，不会撑爆上下文。
    let result = result.map(|output| {
        let provenance = crate::provenance::collect(
            &name,
            mcp_server.as_deref(),
            &ctx.call_id,
            &provenance_args,
            &output,
        );
        let output =
            crate::hygiene::evict_large_result(evictor.as_deref(), &ctx.call_id, label, output);
        ToolRun { output, provenance }
    });
    telemetry.tool_call(label, result.is_ok());
    telemetry.tool_duration(label, started.elapsed().as_secs_f64());
    if matches!(&result, Err(ToolError::Timeout)) {
        telemetry.tool_timeout(label);
    }
    result
}

/// [`execute_tool`] 的主体：只管工具面与超时，不带观测。
async fn execute_tool_inner(
    tool: Option<Arc<dyn Tool>>,
    name: &str,
    ctx: &ToolCtx,
    args: serde_json::Value,
    timeout: Duration,
) -> Result<ToolOutput, ToolError> {
    let Some(tool) = tool else {
        return Err(ToolError::Failed(format!("工具不在本步工具面内: {name}")));
    };
    match tokio::time::timeout(timeout, tool.call(ctx, args)).await {
        // 引擎调工具的**唯一出口**：在这里把 `content = {summary, artifact}`
        // 里的制品提升到 `ToolOutput.artifact`。chart / market 等工具不必各自
        // 改实现，`ToolCallFinished` 与 `tool_result` item 就都有数据了。
        // 显式 `with_artifact` 优先，不被覆盖。
        Ok(outcome) => outcome.map(promote_content_artifact),
        Err(_) => Err(ToolError::Timeout),
    }
}

/// 从工具 JSON content 里自动提升 `artifact` 对象（见 [`execute_tool`]）。
///
/// 只认「顶层是对象且 `artifact` 也是对象」：其它形状（数组、纯文本、
/// `artifact: null`）保持原样，避免把模型文本误当成卡片数据。
fn promote_content_artifact(mut output: ToolOutput) -> ToolOutput {
    if output.artifact.is_some() {
        return output;
    }
    let Ok(serde_json::Value::Object(object)) =
        serde_json::from_str::<serde_json::Value>(&output.content)
    else {
        return output;
    };
    if let Some(artifact) = object.get("artifact").filter(|value| value.is_object()) {
        output.artifact = Some(artifact.clone());
    }
    output
}

/// 第 `attempt` 次重试前的等待：`base * 2^attempt`（attempt 从 0 开始）。
///
/// 故意不引随机数依赖：确定性退避对测试友好，而同一个回合里并发重试的采样很少，
/// 指数退避已经够用；指数上限取 2^16，避免溢出成天文数字。
fn retry_delay(base: Duration, attempt: u32) -> Duration {
    base.saturating_mul(1u32 << attempt.min(16))
}

/// `Instant` 走过的毫秒数（饱和到 `u64`，不会因为超长回合溢出）。
fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// 一步模型调用的缓存指标。
///
/// `hit_ratio` 用 [`Usage::cache_hit_ratio`]（与回合汇总同一口径）。`input_tokens`
/// 为 0 时没有分母，本行按 1.0 记（不告警），并用 `hit_ratio_known=false` 标注。
fn log_step_usage(step: u32, usage: &Usage, tools_len: usize, messages_len: usize) {
    let ratio = usage.cache_hit_ratio();
    tracing::info!(
        step,
        input_tokens = usage.input_tokens,
        cache_read_tokens = usage.cache_read_tokens,
        hit_ratio = ratio.unwrap_or(1.0),
        hit_ratio_known = ratio.is_some(),
        tools_len,
        messages_len,
        "model step"
    );
    if ratio.is_some_and(|ratio| ratio < CACHE_HIT_RATIO_WARN) {
        tracing::warn!(
            step,
            input_tokens = usage.input_tokens,
            cache_read_tokens = usage.cache_read_tokens,
            hit_ratio = ratio.unwrap_or(0.0),
            tools_len,
            messages_len,
            "本步前缀缓存命中率低于 {CACHE_HIT_RATIO_WARN}"
        );
    }
}

/// 回合级缓存汇总（与 `turn_completed.usage` / `GET /v1/runs/{id}.usage` 同源）。
fn log_turn_usage(usage: &Usage) {
    let ratio = usage.cache_hit_ratio();
    tracing::info!(
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        cache_read_tokens = usage.cache_read_tokens,
        hit_ratio = ratio.unwrap_or(1.0),
        hit_ratio_known = ratio.is_some(),
        steps = usage.steps,
        model_ms = usage.model_ms,
        estimated = usage.estimated,
        "回合缓存汇总"
    );
    if ratio.is_some_and(|ratio| ratio < CACHE_HIT_RATIO_WARN) {
        tracing::warn!(
            input_tokens = usage.input_tokens,
            cache_read_tokens = usage.cache_read_tokens,
            hit_ratio = ratio.unwrap_or(0.0),
            "回合前缀缓存命中率低于 {CACHE_HIT_RATIO_WARN}"
        );
    }
    // issue #229：逐模型求和与聚合值不一致说明记账漏了条目——计价会少算，
    // 但回合本身已经跑完，只能告警（测试守住新数据的这条不变量）。
    if !usage.model_usage_is_consistent() {
        tracing::warn!(
            input_tokens = usage.input_tokens,
            output_tokens = usage.output_tokens,
            cache_read_tokens = usage.cache_read_tokens,
            cache_write_tokens = usage.cache_write_tokens,
            model_usage_entries = usage.model_usage.len(),
            "model_usage 之和与回合聚合用量不一致"
        );
    }
}

/// 为什么这一步开了一个新请求序列。字符串是日志/线上 marker 的稳定取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeriesReason {
    /// 工具表在这一步与上一步不同（注册/注销 / schema 变化）。
    ToolsChanged,
    /// 独立 `system` 字段或消息里的前导 system 字节变了（技能清单变化走这里）。
    SystemChanged,
    /// 历史被非追加地改写了（中间件改写 / 压缩）。
    MessagesRewritten,
    /// 回合中途的紧急压缩（估算超过窗口 95%）。
    Compression,
}

impl SeriesReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ToolsChanged => "tools_changed",
            Self::SystemChanged => "system_changed",
            Self::MessagesRewritten => "messages_rewritten",
            Self::Compression => "compression",
        }
    }

    /// 上一步与这一步的请求前缀关系 → 要不要开新 series。
    fn detect(previous: &PrefixState, current: &PrefixState) -> Option<Self> {
        if previous.system != current.system || previous.leading_system != current.leading_system {
            return Some(Self::SystemChanged);
        }
        if !is_append_extension(&previous.messages, &current.messages) {
            return Some(Self::MessagesRewritten);
        }
        if previous.tools != current.tools {
            return Some(Self::ToolsChanged);
        }
        None
    }
}

/// 决定"前缀还能不能续上"的那几块字节。
///
/// 刻意**不含** `Message.id` / `created_at`：它们不进 provider 的线上形状
/// （跨回合历史投影会重新生成），拿它们比较会把"字节完全相同"误判成改写。
#[derive(Debug, Clone, PartialEq)]
struct PrefixState {
    system: Option<String>,
    /// 前导 system 消息（按序）。
    leading_system: Vec<String>,
    tools: Vec<ToolSpec>,
    /// 请求消息的线上形状（role/content/reasoning/tool_calls/tool_call_id）。
    messages: Vec<String>,
}

impl PrefixState {
    fn capture(request: &ModelRequest) -> Self {
        let leading_system = request
            .messages
            .iter()
            .take_while(|message| message.role == Role::System)
            .map(canonical_message)
            .collect();
        Self {
            system: request.system.clone(),
            leading_system,
            tools: request.tools.clone(),
            messages: request
                .messages
                .iter()
                .map(|message| crate::prefix_diag::wire_message(message).to_string())
                .collect(),
        }
    }
}

/// 一条消息的"线上形状"（provider 真正发出去的字段）。
fn canonical_message(message: &Message) -> String {
    let tool_calls: Vec<serde_json::Value> = message
        .tool_calls
        .iter()
        .map(|call| serde_json::json!({ "id": call.id, "name": call.name, "args": call.args }))
        .collect();
    serde_json::json!({
        "role": match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        },
        "content": message.content,
        "reasoning": message.reasoning,
        "tool_calls": tool_calls,
        "tool_call_id": message.tool_call_id,
    })
    .to_string()
}

/// `current` 是不是在 `previous` 之后**只追加**（前者的前 N 条与后者逐字节相同）。
fn is_append_extension(previous: &[String], current: &[String]) -> bool {
    current.len() >= previous.len()
        && previous
            .iter()
            .zip(current.iter())
            .all(|(left, right)| left == right)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use roostbot_core::{ItemId, RunId, ThreadId};
    use serde_json::json;

    use super::*;
    use crate::approval::{ApprovalBroker, ApprovalDecision, ApprovalError, DenyAllBroker};
    use crate::builtin::{ApprovalGate, SystemPrompt, UsageBudget};
    use crate::cancel::CancelFlag;
    use crate::event::{AgentEvent, AgentScope, AgentStatus};
    use crate::inbox::{AgentInbox, InboxKind, InboxMessage};
    use crate::message::ToolCall;
    use crate::middleware::{Middleware, MiddlewareChain};
    use crate::model::{ModelResponse, PieceSink, RetryReason, ScriptedModel};
    use crate::sink::MemorySink;
    use crate::tool::{ToolOutput, ToolSpec};

    #[derive(Debug)]
    struct FixedTool {
        name: &'static str,
        ok: bool,
        used: AtomicBool,
    }

    impl FixedTool {
        fn new(name: &'static str, ok: bool) -> Self {
            Self {
                name,
                ok,
                used: AtomicBool::new(false),
            }
        }
        fn used(&self) -> bool {
            self.used.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl crate::tool::Tool for FixedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(self.name, "测试工具")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.used.store(true, Ordering::SeqCst);
            if self.ok {
                Ok(ToolOutput::text("ok"))
            } else {
                Err(ToolError::Failed("boom".to_owned()))
            }
        }
    }

    /// 返回预置 `ToolOutput` 的工具：验证引擎在工具出口的 artifact 提升。
    #[derive(Debug)]
    struct OutputTool {
        name: &'static str,
        output: ToolOutput,
    }

    #[async_trait]
    impl crate::tool::Tool for OutputTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(self.name, "测试工具")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            Ok(self.output.clone())
        }
    }

    /// 线程级规则命中的 broker（真实实现查 `approval_rules`；这里是恒真）。
    #[derive(Debug)]
    struct AlwaysApprove;

    #[async_trait]
    impl ApprovalBroker for AlwaysApprove {
        async fn request(
            &self,
            _request: crate::approval::ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            panic!("规则命中时不该再问 broker：中断路径才是产品路径");
        }

        async fn is_preapproved(&self, _action: &str) -> bool {
            true
        }
    }

    fn ctx(sink: &MemorySink) -> TurnCtx<'_> {
        TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("hi")],
            sink,
        )
    }

    fn text_response(text: &str) -> ModelResponse {
        ModelResponse {
            text: Some(text.to_owned()),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
            ..ModelResponse::default()
        }
    }

    fn tool_call_response(name: &str) -> ModelResponse {
        ModelResponse {
            tool_calls: vec![ToolCall {
                id: "c1".to_owned(),
                name: name.to_owned(),
                args: json!({}),
            }],
            usage: Usage {
                input_tokens: 3,
                output_tokens: 1,
                ..Usage::default()
            },
            ..ModelResponse::default()
        }
    }

    /// 一次响应里带多个工具调用（并行/串行调度测试用）。
    fn tool_calls_response(names: &[&str]) -> ModelResponse {
        ModelResponse {
            tool_calls: names
                .iter()
                .enumerate()
                .map(|(index, name)| ToolCall {
                    id: format!("c{}", index + 1),
                    name: (*name).to_owned(),
                    args: json!({}),
                })
                .collect(),
            usage: Usage {
                input_tokens: 3,
                output_tokens: 1,
                ..Usage::default()
            },
            ..ModelResponse::default()
        }
    }

    #[derive(Debug)]
    struct SlowTool {
        name: &'static str,
        delay: Duration,
        parallel: bool,
    }

    impl SlowTool {
        fn new(name: &'static str, delay: Duration, parallel: bool) -> Self {
            Self {
                name,
                delay,
                parallel,
            }
        }
    }

    #[async_trait]
    impl crate::tool::Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(self.name, "慢工具")
        }

        fn supports_parallel(&self) -> bool {
            self.parallel
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            tokio::time::sleep(self.delay).await;
            Ok(ToolOutput::text("done"))
        }
    }

    fn registry_with(tools: Vec<Arc<dyn crate::tool::Tool>>) -> ToolRegistry {
        let registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        registry
    }

    /// 可编程的假模型：按脚本返回文本 / 失败，并记录被调用次数。
    #[derive(Debug)]
    enum FakeStep {
        Text(&'static str),
        /// 返回一次工具调用（多步回合测试用）。
        ToolCall(&'static str),
        Fail(ModelError),
        /// 先发一段增量再失败（验证"已发增量不再重试"）。
        DeltaThenFail(ModelError),
        /// 推理分多片推送、然后正文（验证推理被聚合成**一条**事件）。
        ReasoningThenText {
            reasoning: &'static [&'static str],
            text: &'static str,
        },
    }

    #[derive(Debug)]
    struct FakeModel {
        steps: Mutex<VecDeque<FakeStep>>,
        calls: AtomicUsize,
    }

    impl FakeModel {
        fn new(steps: Vec<FakeStep>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn next(&self) -> Option<FakeStep> {
            self.steps.lock().expect("锁未被毒化").pop_front()
        }
    }

    #[async_trait]
    impl Model for FakeModel {
        async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.next() {
                Some(FakeStep::Text(text) | FakeStep::ReasoningThenText { text, .. }) => {
                    Ok(text_response(text))
                }
                Some(FakeStep::ToolCall(name)) => Ok(tool_call_response(name)),
                Some(FakeStep::Fail(err) | FakeStep::DeltaThenFail(err)) => Err(err),
                None => Err(ModelError::Upstream("脚本已耗尽".to_owned())),
            }
        }

        async fn stream(
            &self,
            _request: &ModelRequest,
            sink: PieceSink<'_>,
        ) -> Result<ModelResponse, ModelError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.next() {
                Some(FakeStep::Text(text)) => {
                    sink(StreamPiece::Text(text.to_owned()));
                    Ok(text_response(text))
                }
                Some(FakeStep::ReasoningThenText { reasoning, text }) => {
                    for piece in reasoning {
                        sink(StreamPiece::Reasoning((*piece).to_owned()));
                    }
                    sink(StreamPiece::Text(text.to_owned()));
                    let mut response = text_response(text);
                    response.reasoning = Some(reasoning.join(""));
                    Ok(response)
                }
                Some(FakeStep::ToolCall(name)) => Ok(tool_call_response(name)),
                Some(FakeStep::DeltaThenFail(err)) => {
                    sink(StreamPiece::Text("半截".to_owned()));
                    Err(err)
                }
                Some(FakeStep::Fail(err)) => Err(err),
                None => Err(ModelError::Upstream("脚本已耗尽".to_owned())),
            }
        }
    }

    /// 本步推理要挂到那条 assistant 消息上（思考模式的 provider 续跑时要求回传）。
    #[tokio::test]
    async fn assistant_message_carries_step_reasoning() {
        let engine = Engine::new(
            Arc::new(FakeModel::new(vec![FakeStep::ReasoningThenText {
                reasoning: &["先算", "一下"],
                text: "答案是 7",
            }])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.expect("回合应成功");

        let last = ctx.messages.last().expect("有 assistant 消息");
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(last.reasoning.as_deref(), Some("先算一下"));
    }

    /// 推理按 chunk 进来，但只该产生**一条** `AgentEvent::Reasoning`。
    ///
    /// 回归现场：投影层把 `Reasoning` 当一次性快照（一个事件 = 一个 item），
    /// 按 chunk 发会让前端出现几十条 "Thought for <1s"。
    #[tokio::test]
    async fn reasoning_chunks_are_coalesced_into_one_event() {
        let engine = Engine::new(
            Arc::new(FakeModel::new(vec![FakeStep::ReasoningThenText {
                reasoning: &["先看", "用户", "在问", "什么"],
                text: "答案是 7",
            }])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        engine.run(&mut ctx).await.expect("回合应成功");

        let events = sink.events();
        let reasoning: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Reasoning { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, vec!["先看用户在问什么"], "推理应合并成一条");

        // 顺序：推理在正文之前（否则 UI 里正文会先出现、思考后补）。
        let reasoning_at = events
            .iter()
            .position(|e| matches!(e, AgentEvent::Reasoning { .. }))
            .expect("有推理事件");
        let text_at = events
            .iter()
            .position(|e| matches!(e, AgentEvent::TextDelta { .. }))
            .expect("有正文增量");
        assert!(reasoning_at < text_at, "推理必须排在正文之前");
    }

    #[tokio::test]
    async fn text_turn_streams_and_accumulates_usage() {
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("你好世界")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        match outcome {
            EngineOutcome::Completed { text, usage } => {
                assert_eq!(text, "你好世界");
                assert_eq!(usage.total(), 15);
                // issue #39：步数与模型耗时随 usage 一起回给起跑方（落 runs.usage）。
                assert_eq!(usage.steps, 1, "一次成功响应 = 一步");
                assert!(
                    usage.model_ms < 60_000,
                    "模型耗时应该是个正常的墙钟值: {}",
                    usage.model_ms
                );
            }
            other => panic!("期望完成，得到 {other:?}"),
        }

        let events = sink.events();
        assert!(matches!(events.first(), Some(AgentEvent::RunStarted)));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::TextDelta { text } if text.contains("你"))),
            "应有流式增量"
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn tool_call_runs_and_loop_continues() {
        let tool = Arc::new(FixedTool::new("echo", true));
        let registry = ToolRegistry::new();
        registry.register(tool.clone());

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("echo"),
                text_response("done"),
            ])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let usage = match engine.run(&mut ctx).await.unwrap() {
            EngineOutcome::Completed { usage, .. } => usage,
            other => panic!("期望完成，得到 {other:?}"),
        };
        assert_eq!(usage.steps, 2, "工具调用后继续采样 = 第二步");
        assert!(tool.used(), "工具应被执行");

        let events = sink.events();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolCallStarted { name, .. } if name == "echo"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolCallFinished(outcome) if outcome.ok))
        );
    }

    fn registry_with_output(output: ToolOutput, name: &'static str) -> ToolRegistry {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(OutputTool { name, output }));
        registry
    }

    /// chart / market 的 `content` 是 `{"summary":…,"artifact":{…}}`：引擎在
    /// 调用工具的唯一出口把 artifact 提上来，`ToolCallFinished` 因此带数据。
    #[tokio::test]
    async fn tool_content_artifact_is_promoted_to_the_finished_event() {
        let artifact = json!({
            "type": "chart_annotation",
            "chart_id": "GOOGL:1day",
            "annotations": [{"annotation_id": "ann-1", "type": "price_line", "price": 205.0}],
        });
        let output =
            ToolOutput::text(json!({"summary": "已画 1 条", "artifact": artifact}).to_string());
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("draw_chart_annotation"),
                text_response("done"),
            ])),
            Arc::new(registry_with_output(output, "draw_chart_annotation")),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.unwrap();

        let finished = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished(outcome) => Some(outcome),
                _ => None,
            })
            .expect("应有 ToolCallFinished");
        assert_eq!(
            finished.artifact,
            Some(artifact),
            "content 里的 artifact 要被提升"
        );
    }

    /// 普通文本 / 没有 artifact 键的 JSON：保持 None，不凭空造卡片数据。
    #[tokio::test]
    async fn tool_content_without_artifact_leaves_the_field_empty() {
        for content in [
            "plain text".to_owned(),
            json!({"summary": "没有制品"}).to_string(),
            json!({"summary": "artifact 不是对象", "artifact": null}).to_string(),
        ] {
            let engine = Engine::new(
                Arc::new(ScriptedModel::new(vec![
                    tool_call_response("noop"),
                    text_response("done"),
                ])),
                Arc::new(registry_with_output(ToolOutput::text(content), "noop")),
                MiddlewareChain::new(),
                4,
            );
            let sink = MemorySink::default();
            let mut ctx = ctx(&sink);
            engine.run(&mut ctx).await.unwrap();
            let finished = sink
                .events()
                .into_iter()
                .find_map(|event| match event {
                    AgentEvent::ToolCallFinished(outcome) => Some(outcome),
                    _ => None,
                })
                .expect("应有 ToolCallFinished");
            assert_eq!(finished.artifact, None);
        }
    }

    /// 工具显式 `with_artifact` 时，引擎不得用 content 里的那一份覆盖。
    #[tokio::test]
    async fn explicit_artifact_wins_over_the_content_one() {
        let explicit = json!({"type": "market_card", "symbol": "AAPL"});
        let output = ToolOutput::text(
            json!({"summary": "x", "artifact": {"type": "from_content"}}).to_string(),
        )
        .with_artifact(explicit.clone());
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("quote"),
                text_response("done"),
            ])),
            Arc::new(registry_with_output(output, "quote")),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.unwrap();

        let finished = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished(outcome) => Some(outcome),
                _ => None,
            })
            .expect("应有 ToolCallFinished");
        assert_eq!(finished.artifact, Some(explicit));
    }

    #[tokio::test]
    async fn failed_tool_does_not_end_the_turn() {
        let tool = Arc::new(FixedTool::new("bad", false));
        let registry = ToolRegistry::new();
        registry.register(tool);

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("bad"),
                text_response("recovered"),
            ])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.unwrap();
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(
            sink.events()
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolCallFinished(outcome) if !outcome.ok))
        );
    }

    /// 需要审批 → 回合**终态中断**（不是 Stop：中断是"可续跑"的终态），
    /// 工具不执行，卡片先发出去。
    #[tokio::test]
    async fn approval_gate_interrupts_and_skips_the_tool() {
        let tool = Arc::new(FixedTool::new("place_order", true));
        let registry = ToolRegistry::new();
        registry.register(tool.clone());

        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            Arc::new(DenyAllBroker),
            ["place_order".to_owned()],
        )));

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![tool_call_response("place_order")])),
            Arc::new(registry),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.unwrap();
        assert!(
            matches!(outcome, EngineOutcome::Interrupted { .. }),
            "中断是终态（可续跑），不是 Stop，得到 {outcome:?}"
        );
        assert!(!tool.used(), "未审批的工具不能执行");
        assert!(sink.events().iter().any(
            |e| matches!(e, AgentEvent::ApprovalRequested { action, .. } if action == "place_order")
        ));
    }

    /// 线程级规则命中（`is_preapproved`）→ 不问、直接执行。
    #[tokio::test]
    async fn approval_gate_allows_when_the_rule_matches() {
        let tool = Arc::new(FixedTool::new("place_order", true));
        let registry = ToolRegistry::new();
        registry.register(tool.clone());

        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            Arc::new(AlwaysApprove),
            ["place_order".to_owned()],
        )));

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("place_order"),
                text_response("下单完成"),
            ])),
            Arc::new(registry),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.unwrap();
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used());
    }

    #[tokio::test]
    async fn cancellation_stops_before_the_first_step() {
        let flag = Arc::new(CancelFlag::new());
        flag.cancel();

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("不该被调用")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_cancellation(flag);

        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.unwrap();
        match outcome {
            EngineOutcome::Stopped { reason, .. } => assert!(reason.contains("已取消")),
            other => panic!("期望取消，得到 {other:?}"),
        }
        assert!(
            sink.events()
                .iter()
                .all(|e| !matches!(e, AgentEvent::TextDelta { .. }))
        );
    }

    #[tokio::test]
    async fn step_limit_is_an_error() {
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("nope"),
                tool_call_response("nope"),
            ])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            2,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let err = engine.run(&mut ctx).await.unwrap_err();
        assert!(matches!(err, EngineError::StepLimit(2)));
    }

    #[tokio::test]
    async fn system_prompt_is_prepended_once() {
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(SystemPrompt::new("你是研究助理")));

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("ok")])),
            Arc::new(ToolRegistry::new()),
            chain,
            2,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.unwrap();

        assert_eq!(ctx.messages[0].role, crate::message::Role::System);
        assert_eq!(ctx.messages[0].content, "你是研究助理");
        assert_eq!(
            ctx.messages
                .iter()
                .filter(|m| m.role == crate::message::Role::System)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn usage_budget_stops_the_turn() {
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(UsageBudget::new(12)));

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("nope"),
                text_response("超出预算后不该到这里"),
            ])),
            Arc::new(ToolRegistry::new()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.unwrap();
        assert!(matches!(outcome, EngineOutcome::Stopped { .. }));
    }

    // ---------------------------------------------------------- 并行工具调度

    #[tokio::test]
    async fn parallel_tools_run_concurrently() {
        let registry = registry_with(vec![
            Arc::new(SlowTool::new("slow_a", Duration::from_millis(100), true)),
            Arc::new(SlowTool::new("slow_b", Duration::from_millis(100), true)),
        ]);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_calls_response(&["slow_a", "slow_b"]),
                text_response("done"),
            ])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let started = Instant::now();
        engine.run(&mut ctx).await.expect("回合应成功");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(180),
            "两个 100ms 的并行工具应同时跑完，实际 {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn serial_tools_do_not_overlap() {
        let registry = registry_with(vec![
            Arc::new(SlowTool::new("serial_a", Duration::from_millis(100), false)),
            Arc::new(SlowTool::new("serial_b", Duration::from_millis(100), false)),
        ]);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_calls_response(&["serial_a", "serial_b"]),
                text_response("done"),
            ])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let started = Instant::now();
        engine.run(&mut ctx).await.expect("回合应成功");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(190),
            "两个串行工具不能重叠，实际 {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn events_are_emitted_in_call_order() {
        let registry = registry_with(vec![
            Arc::new(SlowTool::new("first", Duration::from_millis(80), true)),
            Arc::new(SlowTool::new("second", Duration::from_millis(10), true)),
        ]);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_calls_response(&["first", "second"]),
                text_response("done"),
            ])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        engine.run(&mut ctx).await.expect("回合应成功");

        let order: Vec<String> = sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::ToolCallStarted { call_id, .. } => Some(call_id),
                AgentEvent::ToolCallFinished(outcome) => Some(outcome.call_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            ["c1", "c1", "c2", "c2"],
            "第二个工具先完成，事件仍按原始调用顺序发"
        );
    }

    #[tokio::test]
    async fn cancellation_aborts_parallel_tools() {
        let flag = Arc::new(CancelFlag::new());
        let registry = registry_with(vec![
            Arc::new(SlowTool::new("slow_a", Duration::from_millis(200), true)),
            Arc::new(SlowTool::new("slow_b", Duration::from_millis(200), true)),
        ]);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![tool_calls_response(&[
                "slow_a", "slow_b",
            ])])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        )
        .with_cancellation(flag.clone());

        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let canceller = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            canceller.cancel();
        });

        let started = Instant::now();
        let outcome = engine.run(&mut ctx).await.expect("取消不是错误");
        let elapsed = started.elapsed();

        assert!(
            matches!(outcome, EngineOutcome::Stopped { .. }),
            "取消应返回 Stopped，得到 {outcome:?}"
        );
        assert!(
            elapsed < Duration::from_millis(190),
            "取消应立即中止 200ms 的 task，实际 {elapsed:?}"
        );

        let events = sink.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::RunFinished { .. }))
                .count(),
            1,
            "整回合只发一次终态事件"
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Cancelled,
                ..
            })
        ));
        // 已发过 `ToolCallStarted` 的那个（c1 / slow_a）必须补一条合成结果，
        // 否则 items 里会留下没有 tool 消息跟随的 tool_call（下一轮 400）。
        // 还没发过 `ToolCallStarted` 的（c2 / slow_b）不补：它没有 item。
        let finished: Vec<&crate::event::ToolOutcome> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolCallFinished(outcome) => Some(outcome),
                _ => None,
            })
            .collect();
        assert_eq!(finished.len(), 1, "只给已发 ToolCallStarted 的调用补结果");
        assert_eq!(finished[0].call_id, "c1");
        assert!(!finished[0].ok);
        assert!(
            finished[0].preview.contains("已取消"),
            "合成结果要带原因: {}",
            finished[0].preview
        );
        let finished_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ToolCallFinished(_)))
            .expect("应有合成结果事件");
        let end_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::RunFinished { .. }))
            .expect("应有终态事件");
        assert!(finished_at < end_at, "合成结果必须在终态事件之前");
    }

    // -------------------------------------------------------- 可重试错误退避

    #[tokio::test]
    async fn retryable_model_error_is_retried() {
        let model = Arc::new(FakeModel::new(vec![
            FakeStep::Fail(ModelError::Upstream("网络抖动".to_owned())),
            FakeStep::Fail(ModelError::Upstream("429".to_owned())),
            FakeStep::Text("done"),
        ]));
        let engine = Engine::new(
            model.clone(),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_retry_base_delay(Duration::from_millis(1));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("重试后应成功");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert_eq!(model.calls(), 3, "两次失败 + 一次成功");
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, AgentEvent::TextDelta { text } if text == "done"))
        );
    }

    #[tokio::test]
    async fn no_retry_after_deltas_emitted() {
        let model = Arc::new(FakeModel::new(vec![
            FakeStep::DeltaThenFail(ModelError::Upstream("流到一半断了".to_owned())),
            FakeStep::Text("不该被调用"),
        ]));
        let engine = Engine::new(
            model.clone(),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_retry_base_delay(Duration::from_millis(1));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let err = engine.run(&mut ctx).await.unwrap_err();
        assert!(matches!(err, EngineError::Model(ModelError::Upstream(_))));
        assert_eq!(model.calls(), 1, "已发增量后不得重试");

        let events = sink.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TextDelta { .. }))
                .count(),
            1,
            "正文不应重复"
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Failed,
                ..
            })
        ));
    }

    // ------------------------------------------------------ 工具面冻结（快照）

    /// 记录每次采样时请求里广告的工具名——断言"模型这一步看到什么"。
    #[derive(Debug, Default)]
    struct RecordingModel {
        responses: Mutex<VecDeque<ModelResponse>>,
        advertised: Mutex<Vec<Vec<String>>>,
    }

    impl RecordingModel {
        fn new(responses: Vec<ModelResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                advertised: Mutex::new(Vec::new()),
            }
        }

        /// 每一步广告给模型的工具名（按请求里的顺序）。
        fn advertised(&self) -> Vec<Vec<String>> {
            self.advertised.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl Model for RecordingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.advertised
                .lock()
                .expect("锁未被毒化")
                .push(request.tools.iter().map(|spec| spec.name.clone()).collect());
            self.responses
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
        }
    }

    /// 在 `before_model` 里动一次 registry：验证"步内注册/注销推迟到下一步"。
    #[derive(Debug)]
    struct MutateOnBeforeModel {
        registry: ToolRegistry,
        register: Option<Arc<dyn crate::tool::Tool>>,
        remove: Option<&'static str>,
        done: AtomicBool,
    }

    #[async_trait]
    impl Middleware for MutateOnBeforeModel {
        fn name(&self) -> &'static str {
            "test_mutate_registry"
        }

        async fn before_model(&self, _ctx: &mut TurnCtx<'_>, _request: &mut ModelRequest) -> Flow {
            if self.done.swap(true, Ordering::SeqCst) {
                return Flow::Continue;
            }
            if let Some(tool) = &self.register {
                self.registry.register(Arc::clone(tool));
            }
            if let Some(name) = self.remove {
                self.registry.unregister(name);
            }
            Flow::Continue
        }
    }

    /// 在 `before_tool` 里注销一个工具：验证本步仍能执行（快照持有 `Arc`），
    /// 同时验证中间件在 `before_tool` 里看到的 `surface` 就是本步快照。
    #[derive(Debug)]
    struct RemoveOnBeforeTool {
        registry: ToolRegistry,
        name: &'static str,
        surface_had: AtomicBool,
        registry_lost: AtomicBool,
    }

    #[async_trait]
    impl Middleware for RemoveOnBeforeTool {
        fn name(&self) -> &'static str {
            "test_remove_tool"
        }

        async fn before_tool(
            &self,
            _ctx: &mut TurnCtx<'_>,
            call: &crate::message::ToolCall,
            surface: &crate::tool::ToolSurface,
        ) -> Flow {
            if call.name != self.name {
                return Flow::Continue;
            }
            self.surface_had
                .store(surface.get(self.name).is_some(), Ordering::SeqCst);
            self.registry.unregister(self.name);
            self.registry_lost
                .store(self.registry.get(self.name).is_none(), Ordering::SeqCst);
            Flow::Continue
        }
    }

    /// 1. 本步模型请求用的是步初快照：`before_model` 里注销工具，请求里仍然有它。
    #[tokio::test]
    async fn model_request_uses_the_snapshot() {
        let alpha = Arc::new(FixedTool::new("alpha", true));
        let bravo = Arc::new(FixedTool::new("bravo", true));
        let registry = registry_with(vec![alpha, bravo]);
        let handle = registry.clone();

        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(MutateOnBeforeModel {
            registry: registry.clone(),
            register: None,
            remove: Some("bravo"),
            done: AtomicBool::new(false),
        }));

        let model = Arc::new(RecordingModel::new(vec![text_response("ok")]));
        let engine = Engine::new(model.clone(), Arc::new(registry), chain, 4);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        engine.run(&mut ctx).await.expect("回合应成功");

        assert_eq!(
            model.advertised(),
            vec![vec!["alpha".to_owned(), "bravo".to_owned()]],
            "请求里的工具必须来自步初快照"
        );
        assert!(
            handle.get("bravo").is_none(),
            "中间件确实在步内注销了 bravo（快照与 registry 已分叉）"
        );
    }

    /// 2. 步内注册的工具本步不广告、不执行，下一步才出现。
    #[tokio::test]
    async fn tool_added_mid_step_appears_next_step() {
        let alpha = Arc::new(FixedTool::new("alpha", true));
        let late = Arc::new(FixedTool::new("late", true));
        let registry = registry_with(vec![alpha.clone()]);

        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(MutateOnBeforeModel {
            registry: registry.clone(),
            register: Some(late.clone()),
            remove: None,
            done: AtomicBool::new(false),
        }));

        let model = Arc::new(RecordingModel::new(vec![
            tool_call_response("alpha"),
            tool_call_response("late"),
            text_response("done"),
        ]));
        let engine = Engine::new(model.clone(), Arc::new(registry), chain, 4);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(alpha.used());
        assert!(late.used(), "下一步快照里的新工具应可执行");

        assert_eq!(
            model.advertised(),
            vec![
                vec!["alpha".to_owned()],
                vec!["alpha".to_owned(), "late".to_owned()],
                vec!["alpha".to_owned(), "late".to_owned()],
            ],
            "步内注册的 late 只能从下一步开始广告"
        );
    }

    /// 3. 步内注销的工具本步仍能执行（快照持有 `Arc`），下一步不再广告。
    #[tokio::test]
    async fn tool_removed_mid_step_still_runs_in_current_step() {
        let alpha = Arc::new(FixedTool::new("alpha", true));
        let registry = registry_with(vec![alpha.clone()]);
        let handle = registry.clone();

        let remover = Arc::new(RemoveOnBeforeTool {
            registry: registry.clone(),
            name: "alpha",
            surface_had: AtomicBool::new(false),
            registry_lost: AtomicBool::new(false),
        });
        let mut chain = MiddlewareChain::new();
        chain.push(remover.clone());

        let model = Arc::new(RecordingModel::new(vec![
            tool_call_response("alpha"),
            text_response("done"),
        ]));
        let engine = Engine::new(model.clone(), Arc::new(registry), chain, 4);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(alpha.used(), "步内注销不影响本步执行");
        assert!(
            remover.surface_had.load(Ordering::SeqCst),
            "before_tool 看到的 surface 应包含本步工具"
        );
        assert!(
            remover.registry_lost.load(Ordering::SeqCst),
            "registry 里确实已经注销"
        );
        assert!(handle.is_empty());
        assert_eq!(
            model.advertised(),
            vec![vec!["alpha".to_owned()], vec![]],
            "下一步不再广告已注销的工具"
        );
    }

    /// 4. 模型调用快照里没有的工具：返回错误结果、不 panic、回合继续到自然结束。
    #[tokio::test]
    async fn unknown_tool_returns_error_result_not_panic() {
        let registry = registry_with(vec![Arc::new(FixedTool::new("alpha", true))]);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("ghost"),
                text_response("recovered"),
            ])),
            Arc::new(registry),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("回合应继续到结束");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));

        let events = sink.events();
        let rejected = events.iter().find_map(|event| match event {
            AgentEvent::ToolCallFinished(outcome) if !outcome.ok => Some(outcome.preview.clone()),
            _ => None,
        });
        let preview = rejected.expect("应有失败的 ToolCallFinished");
        assert!(
            preview.contains("工具不在本步工具面内: ghost"),
            "错误应指明工具面，实际 {preview}"
        );
        assert!(
            ctx.messages
                .iter()
                .any(|message| message.content.starts_with("ERROR:")),
            "错误应作为工具结果回给模型"
        );
    }

    /// 5. 注册顺序不影响快照顺序：`specs` 始终按名字排序（prompt 缓存友好）。
    #[tokio::test]
    async fn specs_order_is_stable() {
        let forward = registry_with(vec![
            Arc::new(FixedTool::new("charlie", true)),
            Arc::new(FixedTool::new("alpha", true)),
            Arc::new(FixedTool::new("bravo", true)),
        ]);
        let backward = registry_with(vec![
            Arc::new(FixedTool::new("bravo", true)),
            Arc::new(FixedTool::new("charlie", true)),
            Arc::new(FixedTool::new("alpha", true)),
        ]);

        let names = |registry: &ToolRegistry| -> Vec<String> {
            registry
                .surface()
                .specs()
                .iter()
                .map(|spec| spec.name.clone())
                .collect()
        };
        let expected = vec!["alpha".to_owned(), "bravo".to_owned(), "charlie".to_owned()];
        assert_eq!(names(&forward), expected);
        assert_eq!(names(&backward), expected);
    }

    #[tokio::test]
    async fn context_overflow_is_not_retried() {
        let model = Arc::new(FakeModel::new(vec![
            FakeStep::Fail(ModelError::ContextOverflow("上下文超长".to_owned())),
            FakeStep::Text("不该被调用"),
        ]));
        let engine = Engine::new(
            model.clone(),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_retry_base_delay(Duration::from_millis(1));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let err = engine.run(&mut ctx).await.unwrap_err();
        assert!(matches!(
            err,
            EngineError::Model(ModelError::ContextOverflow(_))
        ));
        assert_eq!(model.calls(), 1, "ContextOverflow 重试没有意义");
    }

    /// issue #122 / ADR 0023：瞬时失败在**一轮内重试耗尽**后发 `Retry`，
    /// 且必须排在 `RunFinished` 之前；不可重试的失败不发。
    #[tokio::test]
    async fn retryable_exhaustion_emits_retry_before_run_finished() {
        // 首次 + 默认 3 次重试都失败 = 4 次调用，然后放弃一回合。
        let model = Arc::new(FakeModel::new(vec![
            FakeStep::Fail(ModelError::Upstream("网络抖动".to_owned())),
            FakeStep::Fail(ModelError::Upstream("网络抖动".to_owned())),
            FakeStep::Fail(ModelError::Upstream("网络抖动".to_owned())),
            FakeStep::Fail(ModelError::Upstream("网络抖动".to_owned())),
            FakeStep::Text("不该被调用"),
        ]));
        let engine = Engine::new(
            model.clone(),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_retry_base_delay(Duration::from_millis(1));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        assert!(engine.run(&mut ctx).await.is_err());
        assert_eq!(model.calls(), 4, "首次 + 三次重试");

        let events = sink.events();
        let retry_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::Retry { .. }))
            .expect("可重试失败必须发 Retry");
        let finished_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::RunFinished { .. }))
            .expect("应有终态事件");
        assert!(retry_at < finished_at, "retry 必须在 turn_completed 之前");
        match &events[retry_at] {
            AgentEvent::Retry {
                error_type,
                auto_retry,
                retry_count,
                max_retries,
                ..
            } => {
                assert_eq!(error_type, "upstream_error");
                assert!(*auto_retry);
                assert_eq!(*retry_count, 1);
                assert_eq!(*max_retries, DEFAULT_AUTO_RETRY_MAX);
            }
            other => panic!("位置不对: {other:?}"),
        }
    }

    /// 上下文超长 / 模型拒绝等不可重试失败**不**发 `Retry`（发了会重复烧钱）。
    #[tokio::test]
    async fn non_retryable_failure_emits_no_retry() {
        let model = Arc::new(FakeModel::new(vec![FakeStep::Fail(ModelError::Refused(
            "模型拒绝".to_owned(),
        ))]));
        let engine = Engine::new(
            model,
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_retry_base_delay(Duration::from_millis(1));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        assert!(engine.run(&mut ctx).await.is_err());
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::Retry { .. })),
            "不可重试的失败不应建议重试"
        );
    }
    /// 记录每次请求的假模型：前缀稳定性与工具面顺序都要看"实际发出去的请求"。
    #[derive(Debug, Default)]
    struct CapturingModel {
        steps: Mutex<VecDeque<ModelResponse>>,
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl CapturingModel {
        fn new(steps: Vec<ModelResponse>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn captured(&self) -> Vec<ModelRequest> {
            self.requests.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl Model for CapturingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            self.steps
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
        }
    }

    /// 每步都砍掉最旧一条消息的假压缩器（验证引擎的接线与事件）。
    #[derive(Debug)]
    struct DropOldestHook;

    #[async_trait]
    impl crate::compression::ContextCompression for DropOldestHook {
        async fn compress(
            &self,
            messages: &mut Vec<Message>,
            _header: &crate::compression::CompactionHeader,
        ) -> Option<crate::compression::CompressionReport> {
            if messages.len() < 2 {
                return None;
            }
            let before = u32::try_from(messages.len()).unwrap_or(u32::MAX);
            messages.remove(0);
            Some(crate::compression::CompressionReport {
                strategy: crate::compression::CompactionStrategy::Summary,
                tokens_before: before,
                tokens_after: before.saturating_sub(1),
                dropped_turns: 1,
                summary: Some("旧历史摘要".to_owned()),
                // 摘要调用也是模型调用：引擎必须把它记账（issue #229）。
                usage: Some(Usage {
                    input_tokens: 30,
                    output_tokens: 6,
                    ..Usage::default()
                }),
            })
        }
    }

    #[tokio::test]
    async fn compression_hook_runs_before_each_request_and_emits_item() {
        let model = Arc::new(CapturingModel::new(vec![text_response("好了")]));
        let engine = Engine::new(
            model.clone(),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_compression(Arc::new(DropOldestHook));
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("旧问题"), Message::user("新问题")],
            &sink,
        );

        let outcome = engine.run(&mut ctx).await.expect("压缩不能让回合失败");

        // issue #229：摘要调用是一次真实模型调用，必须单列一条并计入聚合值。
        let usage = outcome.usage();
        assert_eq!(usage.model_usage.len(), 2, "主调用 + 摘要调用各一条");
        assert!(
            usage
                .model_usage
                .iter()
                .any(|entry| entry.input_tokens == 30 && entry.output_tokens == 6),
            "摘要调用的 usage 必须落成独立条目: {:?}",
            usage.model_usage
        );
        assert_eq!(usage.input_tokens, 40, "聚合值 = 主调用 10 + 摘要 30");
        assert!(usage.model_usage_is_consistent());

        let requests = model.captured();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].messages.len(), 1, "请求必须是压缩后的消息");
        assert_eq!(requests[0].messages[0].content, "新问题");
        let compacted = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                AgentEvent::ContextCompacted {
                    strategy,
                    tokens_before,
                    tokens_after,
                    dropped_turns,
                    summary,
                } => Some((
                    strategy,
                    tokens_before,
                    tokens_after,
                    dropped_turns,
                    summary,
                )),
                _ => None,
            })
            .expect("必须发出 ContextCompacted");
        assert_eq!(compacted.0, crate::compression::CompactionStrategy::Summary);
        assert_eq!(compacted.1, 2);
        assert_eq!(compacted.2, 1);
        assert_eq!(compacted.3, 1);
        assert_eq!(compacted.4.as_deref(), Some("旧历史摘要"));
    }

    /// T8b：压缩钩子收到的 header 必须与**本步真正发出的请求**逐字节相同。
    ///
    /// 摘要调用靠它命中热前缀；若引擎在 `before_model` 之前抓头，中间件改写
    /// tools/system 后摘要请求就会失配（这是本次改动挪动压缩位置的原因）。
    #[tokio::test]
    async fn compression_header_matches_the_dispatched_request() {
        #[derive(Debug, Default)]
        struct HeaderCapture {
            header: Mutex<Option<crate::compression::CompactionHeader>>,
        }

        #[async_trait]
        impl crate::compression::ContextCompression for HeaderCapture {
            async fn compress(
                &self,
                _messages: &mut Vec<Message>,
                header: &crate::compression::CompactionHeader,
            ) -> Option<crate::compression::CompressionReport> {
                *self.header.lock().expect("锁未被毒化") = Some(header.clone());
                None
            }
        }

        #[derive(Debug)]
        struct RewriteHead;

        #[async_trait]
        impl Middleware for RewriteHead {
            fn name(&self) -> &'static str {
                "rewrite_head"
            }

            async fn before_model(
                &self,
                _ctx: &mut TurnCtx<'_>,
                request: &mut ModelRequest,
            ) -> Flow {
                // 模拟"中间件在本步改写头部"：摘要请求必须看到改写后的最终值。
                request.system = Some("改写后的 system".to_owned());
                request.tools = vec![ToolSpec {
                    name: "only".to_owned(),
                    description: "只此一个".to_owned(),
                    parameters: json!({ "type": "object" }),
                }];
                Flow::Continue
            }
        }

        let capture = Arc::new(HeaderCapture::default());
        let model = Arc::new(CapturingModel::new(vec![text_response("好了")]));
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(RewriteHead));
        let engine = Engine::new(model.clone(), Arc::new(ToolRegistry::new()), chain, 4)
            .with_compression(capture.clone());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.expect("回合应成功");

        let request = model.captured().pop().expect("一次模型调用");
        let header = capture
            .header
            .lock()
            .expect("锁未被毒化")
            .clone()
            .expect("压缩钩子应被调用");
        assert_eq!(header.system, request.system, "system 必须与最终请求一致");
        assert_eq!(header.tools, request.tools, "tools 必须与最终请求一致");
    }

    #[tokio::test]
    async fn no_hook_means_no_compaction_event() {
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("好了")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.expect("回合应成功");
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ContextCompacted { .. })),
            "没接线时不应有压缩事件"
        );
    }

    #[tokio::test]
    async fn tool_specs_are_byte_stable_across_steps() {
        // 工具可以并发注册/注销；同一步内广告给模型的 specs 必须来自同一份快照，
        // 且跨步顺序稳定（否则 system/tools 前缀每步都变，缓存永远不命中）。
        let registry = Arc::new(registry_with(vec![
            Arc::new(FixedTool::new("echo", true)),
            Arc::new(FixedTool::new("write_file", true)),
        ]));
        let model = Arc::new(CapturingModel::new(vec![
            tool_calls_response(&["echo", "write_file"]),
            text_response("done"),
        ]));
        let engine = Engine::new(model.clone(), registry, MiddlewareChain::new(), 4);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.expect("回合应成功");

        let requests = model.captured();
        assert_eq!(requests.len(), 2, "两步模型调用");
        let first = serde_json::to_string(&requests[0].tools).expect("specs 可序列化");
        let second = serde_json::to_string(&requests[1].tools).expect("specs 可序列化");
        assert_eq!(first, second, "两次 capture 的 tool specs 必须逐字节相同");
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            ["echo", "write_file"],
            "specs 必须按名字排序"
        );
    }

    // ------------------------------------------------------ 收件箱（T9）

    /// 假收件箱：按脚本返回 steering / queued，并记录 claim 次数。
    #[derive(Debug, Default)]
    struct ScriptedInbox {
        steering: Mutex<VecDeque<Vec<InboxMessage>>>,
        queued: Mutex<VecDeque<InboxMessage>>,
        steering_claims: AtomicUsize,
        queued_claims: AtomicUsize,
    }

    impl ScriptedInbox {
        fn new(steering: Vec<Vec<InboxMessage>>, queued: Vec<InboxMessage>) -> Self {
            Self {
                steering: Mutex::new(steering.into()),
                queued: Mutex::new(queued.into()),
                steering_claims: AtomicUsize::new(0),
                queued_claims: AtomicUsize::new(0),
            }
        }

        fn steering_claims(&self) -> usize {
            self.steering_claims.load(Ordering::SeqCst)
        }

        fn queued_claims(&self) -> usize {
            self.queued_claims.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AgentInbox for ScriptedInbox {
        async fn claim_steering(&self, _run_id: RunId) -> Vec<InboxMessage> {
            self.steering_claims.fetch_add(1, Ordering::SeqCst);
            self.steering
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .unwrap_or_default()
        }

        async fn claim_next_queued(&self, _thread_id: ThreadId) -> Option<InboxMessage> {
            self.queued_claims.fetch_add(1, Ordering::SeqCst);
            self.queued.lock().expect("锁未被毒化").pop_front()
        }
    }

    fn steer(text: &str) -> InboxMessage {
        InboxMessage {
            id: ItemId::now(),
            text: text.to_owned(),
            kind: InboxKind::Steer,
        }
    }

    fn queued(text: &str) -> InboxMessage {
        InboxMessage {
            id: ItemId::now(),
            text: text.to_owned(),
            kind: InboxKind::Queue,
        }
    }

    /// 验收 1 + 8：steer 在**下一步**请求末尾出现，且已发出的前缀逐字节不变。
    #[tokio::test]
    async fn steering_is_appended_to_the_next_request_and_the_prefix_is_unchanged() {
        let sink = MemorySink::default();
        let thread = ThreadId::now();
        let run = RunId::now();
        let mut ctx = TurnCtx::new(
            AgentScope::root(thread, run),
            vec![Message::user("hi")],
            &sink,
        );

        let steering = steer("再去看看资产负债表");
        let steering_id = steering.id;
        // 第 0 步没有 steer；第 1 步（工具调用之后）claim 到它。
        let inbox = Arc::new(ScriptedInbox::new(
            vec![Vec::new(), vec![steering.clone()]],
            vec![],
        ));
        let model = Arc::new(CapturingModel::new(vec![
            tool_call_response("no_such_tool"),
            text_response("好的"),
        ]));
        let mut engine = Engine::new(
            model.clone(),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        );
        engine = engine.with_inbox(inbox.clone());

        let outcome = engine.run(&mut ctx).await.expect("回合应完成");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert_eq!(inbox.steering_claims(), 2, "每步组装请求前各 claim 一次");

        let requests = model.captured();
        assert_eq!(requests.len(), 2, "一次工具调用 + 一次收尾");
        // 第一步请求 = [hi]；第二步请求 = [hi, assistant(tool), tool_result, steer]。
        assert_eq!(requests[0].messages.len(), 1);
        let prefix: Vec<Vec<u8>> = requests[0]
            .messages
            .iter()
            .map(|message| serde_json::to_vec(message).expect("消息可序列化"))
            .collect();
        let second_prefix: Vec<Vec<u8>> = requests[1]
            .messages
            .iter()
            .take(prefix.len())
            .map(|message| serde_json::to_vec(message).expect("消息可序列化"))
            .collect();
        assert_eq!(prefix, second_prefix, "已发给模型的前缀必须逐字节不变");
        let last = requests[1].messages.last().expect("有 steer");
        assert_eq!(last.content, "再去看看资产负债表");
        assert!(matches!(last.role, crate::message::Role::User));

        // 事件里带上收件箱 id（映射层据此落 UserMessage item）。
        let spliced = sink.events().into_iter().find_map(|event| match event {
            AgentEvent::InboxSpliced {
                item_id,
                disposition,
                text,
                ..
            } => Some((item_id, disposition, text)),
            _ => None,
        });
        let (item_id, disposition, text) = spliced.expect("必须发 InboxSpliced");
        assert_eq!(item_id, steering_id);
        assert_eq!(disposition, crate::inbox::InboxDisposition::Steered);
        assert_eq!(text, "再去看看资产负债表");
    }

    /// 验收 2 的引擎半边：正常完成时 claim 一条 queued，并交给起跑方。
    #[tokio::test]
    async fn completed_turn_claims_one_queued_prompt() {
        let sink = MemorySink::default();
        let queued_message = queued("然后写个备忘录");
        let inbox = Arc::new(ScriptedInbox::new(
            vec![Vec::new()],
            vec![queued_message.clone()],
        ));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("完成")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_inbox(inbox.clone());

        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("回合应完成");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert_eq!(inbox.queued_claims(), 1);
        assert_eq!(ctx.take_next_turn(), Some(queued_message));
        assert_eq!(ctx.take_next_turn(), None, "只取一次");
        // Claimed 事件必须在 RunFinished 之前（映射层据此置 next_turn_queued）。
        let events = sink.events();
        let claimed = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentEvent::InboxSpliced {
                        disposition: crate::inbox::InboxDisposition::Claimed,
                        ..
                    }
                )
            })
            .expect("必须发 Claimed 事件");
        let finished = events
            .iter()
            .position(|event| matches!(event, AgentEvent::RunFinished { .. }))
            .expect("必须发 RunFinished");
        assert!(claimed < finished, "Claimed 必须在 RunFinished 之前");
    }

    /// 回合失败不 claim 队列：消息留在收件箱，不会变成失败重试循环。
    #[tokio::test]
    async fn failed_turn_keeps_the_queue_pending() {
        let sink = MemorySink::default();
        let inbox = Arc::new(ScriptedInbox::new(vec![Vec::new()], vec![queued("别丢")]));
        // 空脚本 = 第一次调用就报错。
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_inbox(inbox.clone());

        let mut ctx = ctx(&sink);
        let err = engine.run(&mut ctx).await.expect_err("模型失败");
        assert!(matches!(err, EngineError::Model(_)));
        assert_eq!(inbox.queued_claims(), 0, "失败不取队列");
        assert_eq!(ctx.take_next_turn(), None);
    }

    /// 中间件 Stop 不 claim 队列：自动开新回合会绕过 Stop（预算 / 策略）变成循环。
    #[tokio::test]
    async fn stopped_turn_does_not_drain_the_queue() {
        #[derive(Debug)]
        struct StopBeforeTurn;

        #[async_trait]
        impl Middleware for StopBeforeTurn {
            fn name(&self) -> &'static str {
                "test_stop_before_turn"
            }

            async fn before_turn(&self, _ctx: &mut TurnCtx<'_>) -> Flow {
                Flow::Stop {
                    reason: "预算用尽".to_owned(),
                }
            }
        }

        let sink = MemorySink::default();
        let inbox = Arc::new(ScriptedInbox::new(vec![Vec::new()], vec![queued("不该开")]));
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(StopBeforeTurn));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("不会用到")])),
            Arc::new(ToolRegistry::new()),
            chain,
            4,
        )
        .with_inbox(inbox.clone());

        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("Stop 不是错误");
        assert!(matches!(outcome, EngineOutcome::Stopped { .. }));
        assert_eq!(inbox.queued_claims(), 0, "Stop 不取队列");
        assert_eq!(ctx.take_next_turn(), None);
    }

    /// 外部取消（interrupt 路径）是回合边界：队列要能继续跑。
    #[tokio::test]
    async fn cancelled_turn_claims_the_queue() {
        let sink = MemorySink::default();
        let queued_message = queued("接替被打断的回合");
        let inbox = Arc::new(ScriptedInbox::new(
            vec![Vec::new()],
            vec![queued_message.clone()],
        ));
        let cancellation = Arc::new(CancelFlag::new());
        cancellation.cancel();

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("不会用到")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_inbox(inbox.clone())
        .with_cancellation(cancellation);

        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("取消不是错误");
        assert!(matches!(outcome, EngineOutcome::Stopped { .. }));
        assert_eq!(inbox.queued_claims(), 1);
        assert_eq!(ctx.take_next_turn(), Some(queued_message));
    }

    /// `before_tool` 返回 Park：引擎必须在**派发之前**收尾。
    ///
    /// 这是 issue #81 的核心约束：不能先发 `ToolCallStarted` 再挂起，否则历史里
    /// 会留下一条没有结果的工具调用，续跑回合再补一条同 id 的调用就重复了。
    #[derive(Debug)]
    struct ParkBeforeTool {
        tool: &'static str,
    }

    #[async_trait]
    impl Middleware for ParkBeforeTool {
        fn name(&self) -> &'static str {
            "park_before_tool"
        }

        async fn before_tool(
            &self,
            _ctx: &mut TurnCtx<'_>,
            call: &ToolCall,
            _surface: &crate::tool::ToolSurface,
        ) -> Flow {
            if call.name == self.tool {
                Flow::Park {
                    reason: "等待子代理".to_owned(),
                    payload: json!({ "wait_id": "w1" }),
                }
            } else {
                Flow::Continue
            }
        }
    }

    #[tokio::test]
    async fn park_ends_the_turn_before_dispatch() {
        let tool = Arc::new(FixedTool::new("wait_agent", true));
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ParkBeforeTool { tool: "wait_agent" }));
        let tools: Vec<Arc<dyn crate::tool::Tool>> = vec![tool.clone()];
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![tool_call_response("wait_agent")])),
            Arc::new(registry_with(tools)),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("park 不是错误");

        assert!(
            matches!(outcome, EngineOutcome::Parked { .. }),
            "期望 Parked，实际: {outcome:?}"
        );
        assert!(!tool.used(), "park 之后不能再执行工具");
        let events = sink.events();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolCallStarted { .. })),
            "park 发生在 ToolCallStarted 之前，不能留下悬挂调用"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::RunFinished {
                    status: AgentStatus::Interrupted,
                    ..
                }
            )),
            "挂起也是回合终态（RunFinished Interrupted）"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Interrupted { .. })),
            "park 不是审批中断，不能发 Interrupted 事件（前端会画一张没人能答的卡片）"
        );
    }

    /// `ResumeCall::completed`：park 唤醒时结果已经确定，**不再执行工具**。
    #[tokio::test]
    async fn completed_resume_call_is_not_executed() {
        let tool = Arc::new(FixedTool::new("wait_agent", true));
        let tools: Vec<Arc<dyn crate::tool::Tool>> = vec![tool.clone()];
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("收到")])),
            Arc::new(registry_with(tools)),
            MiddlewareChain::new(),
            4,
        )
        .with_resume_calls(vec![ResumeCall::completed(
            ToolCall {
                id: "c1".to_owned(),
                name: "wait_agent".to_owned(),
                args: json!({ "target": "sa-1" }),
            },
            CompletedCall::ok(
                r#"{"message":"子代理完成","timed_out":false}"#,
                "子代理完成",
            ),
        )]);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("续跑应成功");

        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(!tool.used(), "已结算的结果不能再执行工具");
        let events = sink.events();
        assert!(
            events.iter().any(
                |event| matches!(event, AgentEvent::ToolCallStarted { call_id, .. } if call_id == "c1")
            ),
            "续跑回合要把调用物化进历史（成对）"
        );
        let finished = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished(outcome) => Some(outcome),
                _ => None,
            })
            .expect("必须有 ToolCallFinished");
        assert!(finished.ok);
        assert_eq!(finished.preview, "子代理完成");
    }

    /// 审批续跑补出来的 assistant 必须带**被中断那一步**的推理。
    ///
    /// 回归现场：批准 → 执行工具 → 立刻带着工具结果再问模型，这个请求以
    /// tool 消息结尾，DeepSeek 思考模式要求前面每条带 `tool_calls` 的
    /// assistant 都有 `reasoning_content`，缺了整条请求 400
    /// （`The reasoning_content in the thinking mode must be passed back`）。
    #[tokio::test]
    async fn resume_calls_carry_interrupted_step_reasoning() {
        let tool = Arc::new(FixedTool::new("wait_agent", true));
        let tools: Vec<Arc<dyn crate::tool::Tool>> = vec![tool];
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("收到")])),
            Arc::new(registry_with(tools)),
            MiddlewareChain::new(),
            4,
        )
        .with_resume_calls(vec![ResumeCall::completed(
            ToolCall {
                id: "c1".to_owned(),
                name: "wait_agent".to_owned(),
                args: json!({ "target": "sa-1" }),
            },
            CompletedCall::ok(r#"{"message":"子代理完成"}"#, "子代理完成"),
        )])
        .with_resume_reasoning(Some("等一下子代理".to_owned()));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        engine.run(&mut ctx).await.expect("续跑应成功");

        let resumed = ctx
            .messages
            .iter()
            .find(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
            .expect("续跑要物化出带 tool_calls 的 assistant");
        assert_eq!(resumed.tool_calls[0].id, "c1");
        assert_eq!(
            resumed.reasoning.as_deref(),
            Some("等一下子代理"),
            "续跑的 assistant 缺 reasoning_content 会被思考模式判 400"
        );
    }

    /// 续跑调用并进"已经说过话"的那条 assistant 时，推理也要补上。
    ///
    /// 这条路径来自历史投影：模型同一步里既说了话又调了工具，回放时是**一条**
    /// assistant（带正文 + tool_calls）。旧数据 / 未带 reasoning 的历史补上来时
    /// 必须顺手把推理挂上，否则下游同样 400。
    #[tokio::test]
    async fn resume_calls_attach_reasoning_to_merged_assistant() {
        let tool = Arc::new(FixedTool::new("wait_agent", true));
        let tools: Vec<Arc<dyn crate::tool::Tool>> = vec![tool];
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("收到")])),
            Arc::new(registry_with(tools)),
            MiddlewareChain::new(),
            4,
        )
        .with_resume_calls(vec![ResumeCall::completed(
            ToolCall {
                id: "c1".to_owned(),
                name: "wait_agent".to_owned(),
                args: json!({ "target": "sa-1" }),
            },
            CompletedCall::ok(r#"{"message":"子代理完成"}"#, "子代理完成"),
        )])
        .with_resume_reasoning(Some("等一下子代理".to_owned()));
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![
                Message::user("hi"),
                Message::assistant("我先去等一下子代理", Vec::new()),
            ],
            &sink,
        );

        engine.run(&mut ctx).await.expect("续跑应成功");

        let merged = ctx
            .messages
            .iter()
            .find(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
            .expect("调用要并进已有的 assistant");
        assert_eq!(merged.content, "我先去等一下子代理", "正文不能被覆盖");
        assert_eq!(merged.reasoning.as_deref(), Some("等一下子代理"));
        // 不能多出一条空的 assistant（实时上下文与下一回合投影会分叉）。
        let with_calls = ctx
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
            .count();
        assert_eq!(with_calls, 1, "并进已有 assistant，不能再 push 一条");
    }

    /// 记录每次请求消息的模型：验证 80% handoff 注入。
    #[derive(Debug)]
    struct HandoffRecordingModel {
        responses: Mutex<VecDeque<ModelResponse>>,
        requests: Mutex<Vec<Vec<Message>>>,
    }

    impl HandoffRecordingModel {
        fn new(responses: Vec<ModelResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn next(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .expect("锁未被毒化")
                .push(request.messages.clone());
            self.responses
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
        }

        fn requests(&self) -> Vec<Vec<Message>> {
            self.requests.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl Model for HandoffRecordingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.next(request)
        }

        async fn stream(
            &self,
            request: &ModelRequest,
            _sink: PieceSink<'_>,
        ) -> Result<ModelResponse, ModelError> {
            self.next(request)
        }
    }

    /// 慢工具：验证墙钟只在一批工具结束后检查，执行中不打断。
    #[derive(Debug)]
    struct WallClockSlowTool {
        delay: Duration,
    }

    #[async_trait]
    impl crate::tool::Tool for WallClockSlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>("slow", "慢工具")
        }
        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            tokio::time::sleep(self.delay).await;
            Ok(ToolOutput::text("slow done"))
        }
    }

    #[test]
    fn step_budget_normalization_and_handoff_point() {
        assert_eq!(normalize_max_steps(0), 1);
        assert_eq!(normalize_max_steps(7), 7);
        assert_eq!(normalize_max_steps(MAX_STEPS_CAP + 1), MAX_STEPS_CAP);
        assert_eq!(handoff_step(10), 8);
        assert_eq!(handoff_step(50), 40);
        assert_eq!(handoff_step(1), 0);
        assert_eq!(handoff_step(2), 2);
    }

    /// issue #79：80% 注入一次 handoff；到顶仍然是 StepLimit。
    #[tokio::test]
    async fn step_budget_handoff_is_injected_once_and_step_limit_still_applies() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(FixedTool::new("echo", true)));
        let responses = (0..10).map(|_| tool_call_response("echo")).collect();
        let model = Arc::new(HandoffRecordingModel::new(responses));
        let engine = Engine::new(
            model.clone(),
            Arc::new(registry),
            MiddlewareChain::new(),
            10,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let err = engine.run(&mut ctx).await.unwrap_err();
        assert!(matches!(err, EngineError::StepLimit(10)));

        let requests = model.requests();
        assert_eq!(requests.len(), 10, "10 步都应请求模型");
        let counts: Vec<usize> = requests
            .iter()
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| {
                        message.role == Role::System && message.content.contains("预算提醒")
                    })
                    .count()
            })
            .collect();
        assert_eq!(counts[6], 0, "第 7 次请求还没到 80%: {counts:?}");
        assert_eq!(counts[7], 1, "第 8 次请求（80%）注入一次: {counts:?}");
        assert!(
            counts[7..].iter().all(|count| *count == 1),
            "注入一次后只应保留一条，不重复: {counts:?}"
        );
        assert_eq!(
            counts.iter().sum::<usize>(),
            3,
            "只有第 8/9/10 次请求各带一条"
        );
    }

    /// issue #79：墙钟只在回合边界检查；工具执行中不打断，超限给结构化 stopped。
    #[tokio::test]
    async fn wall_clock_stops_at_a_turn_boundary_not_mid_tool() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(WallClockSlowTool {
            delay: Duration::from_millis(120),
        }));
        let model = Arc::new(HandoffRecordingModel::new(vec![
            tool_call_response("slow"),
            text_response("不应该走到这一步"),
        ]));
        let engine = Engine::new(model.clone(), Arc::new(registry), MiddlewareChain::new(), 5)
            .with_max_wall_clock(Duration::from_millis(50));

        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("墙钟停止不是错误");

        match outcome {
            EngineOutcome::Stopped { reason, .. } => {
                assert!(reason.contains("wall_clock_limit"), "reason={reason}");
            }
            other => panic!("期望结构化 Stopped，得到 {other:?}"),
        }
        assert_eq!(
            model.requests().len(),
            1,
            "第二步边界就应停止，不再请求模型"
        );
        assert!(
            sink.events().iter().any(|event| matches!(
                event,
                AgentEvent::ToolCallFinished(ToolOutcome { ok: true, .. })
            )),
            "工具必须完整跑完再在边界停下"
        );
    }
    // ---- issue #187：模型降级链 -------------------------------------------------

    /// 构造带一条降级链的引擎。`max_model_retries = 0` 让每跳只试一次（否则每个
    /// 测试都要等退避 sleep）。
    fn engine_with_fallbacks(primary: Arc<dyn Model>, backup: Arc<dyn Model>) -> Engine {
        Engine::new(
            primary,
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_model_key("primary-model")
        .with_max_model_retries(0)
        .with_fallbacks(vec![FallbackModel {
            model: backup,
            key: "backup-model".to_owned(),
            provider: "backup-provider".to_owned(),
        }])
    }

    /// issue #229 验收：单模型回合只记一条，provider / model / token 字段正确，
    /// 且逐模型求和与聚合值一致。
    #[tokio::test]
    async fn single_model_turn_records_one_model_usage_entry() {
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("hello")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_model_key("deepseek-chat")
        .with_model_provider("deepseek");

        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        let usage = outcome.usage();

        assert_eq!(usage.model_usage.len(), 1);
        let entry = &usage.model_usage[0];
        assert_eq!(entry.model, "deepseek-chat");
        assert_eq!(entry.provider.as_deref(), Some("deepseek"));
        assert_eq!(entry.input_tokens, 10);
        assert_eq!(entry.output_tokens, 5);
        assert_eq!(entry.source, None, "普通回合没有子代理来源标记");
        assert!(!entry.byok);
        assert!(!entry.estimated);
        assert!(usage.model_usage_is_consistent());
    }

    /// issue #229 验收：降级前后两个模型的用量分别记录，不合并成一条。
    #[tokio::test]
    async fn fallback_turn_records_each_served_model_separately() {
        let primary = Arc::new(FakeModel::new(vec![
            FakeStep::ToolCall("echo"),
            FakeStep::Fail(ModelError::upstream(RetryReason::RateLimit, "429")),
        ]));
        let backup = Arc::new(FakeModel::new(vec![FakeStep::Text("兜底成功")]));
        let registry = ToolRegistry::new();
        registry.register(Arc::new(FixedTool::new("echo", true)));
        let engine = Engine::new(primary, Arc::new(registry), MiddlewareChain::new(), 4)
            .with_model_key("primary-model")
            .with_model_provider("primary-provider")
            .with_max_model_retries(0)
            .with_fallbacks(vec![FallbackModel {
                model: backup,
                key: "backup-model".to_owned(),
                provider: "backup-provider".to_owned(),
            }]);

        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("降级后应成功");
        let usage = outcome.usage();

        assert_eq!(usage.steps, 2);
        assert_eq!(usage.fallbacks, 1);
        assert_eq!(usage.model_usage.len(), 2, "两个模型分别记录");
        assert_eq!(usage.model_usage[0].model, "primary-model");
        assert_eq!(
            usage.model_usage[0].provider.as_deref(),
            Some("primary-provider")
        );
        assert_eq!(usage.model_usage[1].model, "backup-model");
        assert_eq!(
            usage.model_usage[1].provider.as_deref(),
            Some("backup-provider")
        );
        assert_eq!(usage.model_usage[0].input_tokens, 3);
        assert_eq!(usage.model_usage[1].input_tokens, 10);
        assert!(usage.model_usage_is_consistent());
    }

    /// issue #229 验收：子代理来源可区分（子代理在存储上是独立 run）。
    #[tokio::test]
    async fn subagent_turn_marks_model_usage_source() {
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![text_response("child")])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_model_key("child-model")
        .with_model_provider("child-provider")
        .with_usage_source("subagent");

        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        let entry = &outcome.usage().model_usage[0];
        assert_eq!(entry.source.as_deref(), Some("subagent"));
    }

    /// 主模型 429 → 自动切到 fallback，回合成功，事件与 usage 都记上了。
    #[tokio::test]
    async fn fallback_switches_models_after_a_rate_limit_and_records_it() {
        let primary = Arc::new(FakeModel::new(vec![FakeStep::Fail(ModelError::upstream(
            RetryReason::RateLimit,
            "429: rate limited",
        ))]));
        let backup = Arc::new(FakeModel::new(vec![FakeStep::Text("兜底成功")]));
        let engine = engine_with_fallbacks(primary.clone(), backup.clone());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("主模型失败但降级成功");
        match &outcome {
            EngineOutcome::Completed { text, usage } => {
                assert_eq!(text, "兜底成功");
                // 观测口径（issue #187）：实际服务的模型 + 降级次数。
                assert_eq!(usage.model.as_deref(), Some("backup-model"));
                assert_eq!(usage.fallbacks, 1);
                assert_eq!(usage.steps, 1, "降级不额外计步");
            }
            other => panic!("期望完成，得到 {other:?}"),
        }
        assert_eq!(primary.calls(), 1);
        assert_eq!(backup.calls(), 1);

        let events = sink.events();
        let fallback = events
            .iter()
            .find(|event| matches!(event, AgentEvent::ModelFallback { .. }))
            .expect("应有 model_fallback 事件");
        match fallback {
            AgentEvent::ModelFallback {
                from_model,
                to_model,
                from_is_primary,
                error,
                attempts_on_from,
                to_provider,
            } => {
                assert_eq!(from_model, "primary-model");
                assert_eq!(to_model, "backup-model");
                assert!(*from_is_primary);
                assert!(error.contains("429"), "错误原文要带给前端: {error}");
                assert_eq!(*attempts_on_from, 1);
                assert_eq!(to_provider.as_deref(), Some("backup-provider"));
            }
            other => panic!("期望降级事件，得到 {other:?}"),
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Retry { .. })),
            "降级成功不是失败：不该发 retry 帧"
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                ..
            })
        ));
    }

    /// 超时与网络抖动同属可降级失败（issue #187 验收要求覆盖 429 / 5xx / 超时）。
    #[tokio::test]
    async fn timeout_also_degrades() {
        let primary = Arc::new(FakeModel::new(vec![FakeStep::Fail(ModelError::upstream(
            RetryReason::Timeout,
            "request timed out",
        ))]));
        let backup = Arc::new(FakeModel::new(vec![FakeStep::Text("超时后兜底")]));
        let engine = engine_with_fallbacks(primary.clone(), backup.clone());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("超时后应降级成功");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert_eq!(backup.calls(), 1);
        assert_eq!(outcome.usage().model.as_deref(), Some("backup-model"));
        assert_eq!(outcome.usage().fallbacks, 1);
    }

    /// 内容拒绝**不是**可降级失败：换模型只会重复烧钱，回合照旧失败。
    #[tokio::test]
    async fn refusal_is_not_degradable() {
        let primary = Arc::new(FakeModel::new(vec![FakeStep::Fail(ModelError::Refused(
            "content filter".to_owned(),
        ))]));
        let backup = Arc::new(FakeModel::new(vec![FakeStep::Text("不该走到这里")]));
        let engine = engine_with_fallbacks(primary.clone(), backup.clone());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        assert!(engine.run(&mut ctx).await.is_err(), "拒绝应让回合失败");
        assert_eq!(primary.calls(), 1);
        assert_eq!(backup.calls(), 0, "拒绝之后不该再换模型");
        let events = sink.events();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ModelFallback { .. })),
            "拒绝不是可降级错误"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Retry { .. })),
            "不可重试的失败不发 retry 帧（与引入降级前一致）"
        );
    }

    /// 已经吐过增量就**不能**换模型：否则前端会把两个模型的半句话拼在一起。
    #[tokio::test]
    async fn no_fallback_after_a_delta_was_streamed() {
        let primary = Arc::new(FakeModel::new(vec![FakeStep::DeltaThenFail(
            ModelError::upstream(RetryReason::Server, "503: down"),
        )]));
        let backup = Arc::new(FakeModel::new(vec![FakeStep::Text("不该走到这里")]));
        let engine = engine_with_fallbacks(primary.clone(), backup.clone());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        assert!(engine.run(&mut ctx).await.is_err());
        assert_eq!(primary.calls(), 1);
        assert_eq!(backup.calls(), 0, "已发增量之后不能换模型");
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ModelFallback { .. }))
        );
    }

    /// 整条链都失败：行为与引入降级前一模一样 —— 一条 `retry` + `RunFinished{Failed}`。
    #[tokio::test]
    async fn whole_chain_failing_keeps_the_retry_contract() {
        let primary = Arc::new(FakeModel::new(vec![FakeStep::Fail(ModelError::upstream(
            RetryReason::RateLimit,
            "429",
        ))]));
        let backup = Arc::new(FakeModel::new(vec![FakeStep::Fail(ModelError::upstream(
            RetryReason::Server,
            "503",
        ))]));
        let engine = engine_with_fallbacks(primary.clone(), backup.clone());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        assert!(engine.run(&mut ctx).await.is_err());
        assert_eq!(primary.calls(), 1);
        assert_eq!(backup.calls(), 1, "主模型失败后要试过候选");

        let events = sink.events();
        let retries: Vec<&AgentEvent> = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::Retry { .. }))
            .collect();
        assert_eq!(retries.len(), 1, "整条链失败只发一条 retry 帧");
        // 终态事件恰好一条，且是 Failed——不能因为降级多出几条。
        let finished: Vec<&AgentEvent> = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::RunFinished { .. }))
            .collect();
        assert_eq!(finished.len(), 1);
        assert!(matches!(
            finished[0],
            AgentEvent::RunFinished {
                status: AgentStatus::Failed,
                ..
            }
        ));
    }

    /// `after_tool(&mut ToolOutput)` 的追加段必须同时进：
    /// 下一次模型请求里的 `tool_result`，以及 `ToolCallFinished` 的 preview。
    #[derive(Debug)]
    struct AppendAfterTool;

    #[async_trait]
    impl Middleware for AppendAfterTool {
        fn name(&self) -> &'static str {
            "append_after_tool"
        }

        async fn after_tool(
            &self,
            _ctx: &mut TurnCtx<'_>,
            _call_id: &str,
            output: &mut ToolOutput,
        ) -> Flow {
            output.content.push_str("\nVERIFY: ok");
            output.preview.push_str("\nVERIFY: ok");
            Flow::Continue
        }
    }

    #[tokio::test]
    async fn after_tool_append_reaches_model_and_finished_event() {
        let model = Arc::new(CapturingModel::new(vec![
            tool_call_response("write_file"),
            text_response("done"),
        ]));
        let registry = Arc::new(registry_with(vec![Arc::new(FixedTool::new(
            "write_file",
            true,
        ))]));
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(AppendAfterTool));
        let engine = Engine::new(model.clone(), registry, chain, 4);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));

        let requests = model.captured();
        assert_eq!(requests.len(), 2, "工具调用 + 收尾");
        let tool_message = requests[1]
            .messages
            .iter()
            .find(|message| message.role == crate::message::Role::Tool)
            .expect("下一步请求里应有 tool_result");
        assert_eq!(tool_message.content, "ok\nVERIFY: ok");

        let finished = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished(outcome) => Some(outcome),
                _ => None,
            })
            .expect("应有 ToolCallFinished");
        assert!(finished.preview.contains("VERIFY: ok"));
    }
}

#[cfg(test)]
mod order_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use roostbot_core::{RunId, ThreadId};

    use super::*;
    use crate::event::AgentScope;
    use crate::message::Message;
    use crate::middleware::MiddlewareChain;
    use crate::model::{ModelResponse, ScriptedModel, Usage};
    use crate::sink::MemorySink;
    use crate::tool::{ToolOutput, ToolSpec};

    /// 记录"开始执行"的顺序，可选 sleep 制造乱序。
    #[derive(Debug)]
    struct OrderTool {
        name: &'static str,
        parallel: bool,
        sleep_ms: u64,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Tool for OrderTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(self.name, "顺序测试用")
        }

        fn supports_parallel(&self) -> bool {
            self.parallel
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.log.lock().unwrap().push(self.name);
            tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
            Ok(ToolOutput::text("ok"))
        }
    }

    fn registry(tools: Vec<Arc<dyn Tool>>) -> Arc<ToolRegistry> {
        let registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        Arc::new(registry)
    }

    fn call(name: &str, id: &str) -> crate::message::ToolCall {
        crate::message::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            args: serde_json::json!({}),
        }
    }

    fn response(calls: Vec<crate::message::ToolCall>) -> ModelResponse {
        ModelResponse {
            tool_calls: calls,
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    async fn run(engine: &Engine) -> EngineOutcome {
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("go")],
            &sink,
        );
        engine.run(&mut ctx).await.expect("回合应成功")
    }

    /// 模型响应里的 provider 不透明内容必须同时：
    /// 1. 挂到本步 assistant 消息上（同一回合的下一步请求直接回放）；
    /// 2. 发一条内部事件（跨回合 / 审批续跑时落 item 恢复）。
    #[tokio::test]
    async fn provider_opaque_is_attached_to_the_assistant_and_emitted() {
        let blocks = vec![crate::message::ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: Some("sig-1".into()),
        }];
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("go")],
            &sink,
        );
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                ModelResponse {
                    tool_calls: vec![call("missing", "c1")],
                    opaque: blocks.clone(),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
                ModelResponse::default(),
            ])),
            registry(Vec::new()),
            MiddlewareChain::new(),
            4,
        );

        engine.run(&mut ctx).await.expect("回合应成功");

        let assistant = ctx
            .messages
            .iter()
            .find(|message| !message.tool_calls.is_empty())
            .expect("应有带工具调用的 assistant 消息");
        assert_eq!(assistant.opaque, blocks);
        assert!(assistant.content.is_empty(), "签名不能混进用户可见正文");
        assert!(sink.events().iter().any(|event| matches!(
            event,
            AgentEvent::ProviderOpaque { blocks: emitted } if *emitted == blocks
        )));
    }

    /// 核心断言：串行工具的执行先后必须等于**调用先后**。
    ///
    /// 之前的实现让每个 task 内部各自抢写锁，先后取决于 tokio 调度；
    /// `spawn_agent` 紧跟 `wait_agent` 这种组合会偶发"未知子代理"。
    #[tokio::test]
    async fn serial_tools_run_in_call_order() {
        let log = Arc::new(Mutex::new(Vec::new()));
        // 第一个故意更慢：如果顺序靠调度，大概率会被后者超过。
        let first = Arc::new(OrderTool {
            name: "first",
            parallel: false,
            sleep_ms: 60,
            log: Arc::clone(&log),
        });
        let second = Arc::new(OrderTool {
            name: "second",
            parallel: false,
            sleep_ms: 1,
            log: Arc::clone(&log),
        });

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                response(vec![call("first", "c1"), call("second", "c2")]),
                ModelResponse::default(),
            ])),
            registry(vec![first, second]),
            MiddlewareChain::new(),
            4,
        );

        run(&engine).await;
        assert_eq!(*log.lock().unwrap(), vec!["first", "second"]);
    }

    /// 并行工具不受影响：仍然并发（总耗时明显小于累加）。
    #[tokio::test]
    async fn parallel_tools_still_overlap() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let a = Arc::new(OrderTool {
            name: "a",
            parallel: true,
            sleep_ms: 120,
            log: Arc::clone(&log),
        });
        let b = Arc::new(OrderTool {
            name: "b",
            parallel: true,
            sleep_ms: 120,
            log: Arc::clone(&log),
        });

        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                response(vec![call("a", "c1"), call("b", "c2")]),
                ModelResponse::default(),
            ])),
            registry(vec![a, b]),
            MiddlewareChain::new(),
            4,
        );

        let started = std::time::Instant::now();
        run(&engine).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "并行工具应重叠执行，实际耗时 {elapsed:?}"
        );
    }
}

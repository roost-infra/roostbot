//! 循环本身：流式、取消、工具超时、审批钩子、用量累计。
//!
//! 不变量（改动时不要破坏）：
//! 1. 每个回合**恰好**一个终态事件（`RunFinished`）；
//! 2. 工具失败不终止回合，而是作为 tool 消息回给模型；
//! 3. 取消是协作式的：在检查点退出并发终态，不靠 drop future；
//! 4. 流式增量只发一次（发出后不再用 `response.text` 重复发）；
//! 5. 工具可以并发执行，但事件按**原始调用顺序**发（重放稳定）；
//! 6. 已发出流式增量后不再重试采样（否则正文会重复）。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use crate::cancel::{CancelReason, Cancellation};
use crate::event::{AgentEvent, AgentStatus, ToolOutcome};
use crate::message::{Message, ToolCall};
use crate::middleware::{Flow, MiddlewareChain, TurnCtx};
use crate::model::{Model, ModelError, ModelRequest, StreamPiece, Usage};
use crate::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry};

/// 工具闸门的许可：读（可并发）或写（互斥）。
///
/// 用 `owned` 守卫是因为许可要在 `spawn` 之后仍存活，与 `Arc<RwLock<()>>` 的生命周期解耦。
/// 守卫本身只承担"持有即占锁"的作用，所以字段刻意不读。
#[allow(dead_code)]
enum GatePermit {
    Read(tokio::sync::OwnedRwLockReadGuard<()>),
    Write(tokio::sync::OwnedRwLockWriteGuard<()>),
}

/// 单个工具调用的默认超时。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// 回合内模型调用最多重试几次（不含首次尝试）。默认 3 次。
pub const DEFAULT_MAX_MODEL_RETRIES: u32 = 3;

/// 重试退避的基数：第 n 次重试前等 `base * 2^(n-1)`。默认 250ms。
pub const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

/// 取消轮询间隔。`Cancellation` 只有同步查询，引擎在等工具时按这个间隔轮询。
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);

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
}

impl EngineOutcome {
    #[must_use]
    pub const fn usage(&self) -> &Usage {
        match self {
            Self::Completed { usage, .. }
            | Self::Stopped { usage, .. }
            | Self::Interrupted { usage, .. } => usage,
        }
    }
}

pub struct Engine {
    model: Arc<dyn Model>,
    tools: Arc<ToolRegistry>,
    middlewares: MiddlewareChain,
    max_steps: u32,
    tool_timeout: Duration,
    max_model_retries: u32,
    retry_base_delay: Duration,
    cancellation: Option<Arc<dyn Cancellation>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("tools", &self.tools)
            .field("middlewares", &self.middlewares.names())
            .field("max_steps", &self.max_steps)
            .field("tool_timeout", &self.tool_timeout)
            .field("max_model_retries", &self.max_model_retries)
            .field("retry_base_delay", &self.retry_base_delay)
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
            tools,
            middlewares,
            max_steps,
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            max_model_retries: DEFAULT_MAX_MODEL_RETRIES,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = timeout;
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

        if let Flow::Stop { reason } = self.middlewares.before_turn(ctx).await {
            return self.finish_stopped(ctx, reason, Usage::default()).await;
        }

        let mut usage = Usage::default();

        for step in 0..self.max_steps {
            ctx.step = step;

            if let Some(reason) = self.cancelled_reason() {
                return self
                    .finish_cancelled(ctx, format!("已取消（{}）", reason.as_str()), usage)
                    .await;
            }

            let mut request = ModelRequest {
                system: None,
                messages: ctx.messages.clone(),
                tools: self.tools.specs(),
                temperature: None,
                max_output_tokens: None,
            };

            match self.middlewares.before_model(ctx, &mut request).await {
                Flow::Continue => {}
                Flow::Stop { reason } => return self.finish_stopped(ctx, reason, usage).await,
                Flow::Interrupt { reason, payload } => {
                    return self.finish_interrupted(ctx, reason, payload, usage).await;
                }
            }

            // 流式调用：增量在回调里立刻变成事件，最终的 `response.text` 只作兜底。
            // 可重试错误在 `stream_with_retry` 里退避重试；已发增量则不再重试。
            let streamed = match self.stream_with_retry(ctx, &request).await {
                Ok(streamed) => streamed,
                Err(err) => {
                    ctx.emit(AgentEvent::RunFinished {
                        status: AgentStatus::Failed,
                        error: Some(err.to_string()),
                    });
                    self.middlewares.after_turn(ctx).await;
                    return Err(EngineError::Model(err));
                }
            };
            let StreamedResponse {
                response,
                text: streamed_text,
                reasoning: streamed_reasoning,
            } = streamed;
            let mut response = response;

            usage.add(response.usage);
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

            let tool_calls = response.tool_calls.clone();
            ctx.messages.push(Message::assistant(
                response.text.clone().unwrap_or_default(),
                tool_calls.clone(),
            ));

            match self.middlewares.after_model(ctx, &mut response).await {
                Flow::Continue => {}
                Flow::Stop { reason } => return self.finish_stopped(ctx, reason, usage).await,
                Flow::Interrupt { reason, payload } => {
                    return self.finish_interrupted(ctx, reason, payload, usage).await;
                }
            }

            if tool_calls.is_empty() {
                let text = response.text.clone().unwrap_or_default();
                ctx.emit(AgentEvent::RunFinished {
                    status: AgentStatus::Completed,
                    error: None,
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
                match self.middlewares.before_tool(ctx, &call).await {
                    Flow::Continue => {}
                    Flow::Stop { reason } => {
                        abort_all(&dispatched);
                        return self.finish_stopped(ctx, reason, usage).await;
                    }
                    Flow::Interrupt { reason, payload } => {
                        abort_all(&dispatched);
                        return self.finish_interrupted(ctx, reason, payload, usage).await;
                    }
                }

                let tool = self.tools.get(&call.name);
                let parallel = tool.as_ref().is_some_and(|tool| tool.supports_parallel());
                let tool_ctx = ToolCtx {
                    thread_id: ctx.scope.thread_id,
                    run_id: ctx.scope.run_id,
                    call_id: call.id.clone(),
                };
                let name = call.name.clone();
                let args = call.args.clone();
                let timeout = self.tool_timeout;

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

                let handle = tokio::spawn(async move {
                    let _permit = permit;
                    execute_tool(tool, name, &tool_ctx, args, timeout).await
                });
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
                    // 被中止的工具可能留下 `ToolCallStarted` 而没有 `ToolCallFinished`；
                    // 这没问题——回合的终态事件已经把它截断，且只发一次。
                    abort_all(&dispatched);
                    let reason = self.cancelled_reason().map_or_else(
                        || "已取消".to_owned(),
                        |reason| format!("已取消（{}）", reason.as_str()),
                    );
                    return self.finish_cancelled(ctx, reason, usage).await;
                };

                let result = match joined {
                    Ok(result) => result,
                    Err(join_err) => {
                        Err(ToolError::Failed(format!("工具任务异常结束: {join_err}")))
                    }
                };

                match result {
                    Ok(output) => {
                        // 工具捎带的事件（计划更新等）先发，再发结果。
                        for event in output.events.clone() {
                            ctx.emit(event);
                        }
                        ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                            call_id: call.id.clone(),
                            ok: true,
                            preview: output.preview.clone(),
                        }));
                        ctx.messages.push(Message::tool_result(
                            call.id.clone(),
                            output.content.clone(),
                        ));
                        if let Flow::Stop { reason } =
                            self.middlewares.after_tool(ctx, &call.id, &output).await
                        {
                            abort_all(&dispatched);
                            return self.finish_stopped(ctx, reason, usage).await;
                        }
                    }
                    Err(err) => {
                        ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                            call_id: call.id.clone(),
                            ok: false,
                            preview: err.to_string(),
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

        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Failed,
            error: Some("step limit".to_owned()),
        });
        self.middlewares.after_turn(ctx).await;
        Err(EngineError::StepLimit(self.max_steps))
    }

    /// 采样，带可重试错误的指数退避。
    ///
    /// **硬约束**：本次尝试一旦已经通过 sink 发出任何增量（`TextDelta` / `Reasoning`），
    /// 就不再重试——重试会把正文重复一遍。已发增量时直接按失败收尾。
    /// 每次失败都 `warn!`，带上 attempts，便于线上观测。
    async fn stream_with_retry(
        &self,
        ctx: &mut TurnCtx<'_>,
        request: &ModelRequest,
    ) -> Result<StreamedResponse, ModelError> {
        let mut attempt: u32 = 0;
        loop {
            let mut streamed_text = String::new();
            let mut streamed_reasoning = String::new();
            let mut emitted_delta = false;

            let result = {
                let mut sink = |piece: StreamPiece| {
                    emitted_delta = true;
                    match piece {
                        StreamPiece::Text(text) => {
                            streamed_text.push_str(&text);
                            ctx.emit(AgentEvent::TextDelta { text });
                        }
                        StreamPiece::Reasoning(text) => {
                            streamed_reasoning.push_str(&text);
                            ctx.emit(AgentEvent::Reasoning { text });
                        }
                    }
                };
                self.model.stream(request, &mut sink).await
            };

            match result {
                Ok(response) => {
                    return Ok(StreamedResponse {
                        response,
                        text: streamed_text,
                        reasoning: streamed_reasoning,
                    });
                }
                Err(err) => {
                    let retryable = err.is_retryable();
                    if !retryable || emitted_delta || attempt >= self.max_model_retries {
                        tracing::warn!(
                            attempts = attempt.saturating_add(1),
                            retryable,
                            emitted_delta,
                            error = %err,
                            "模型调用失败，不再重试"
                        );
                        return Err(err);
                    }

                    let delay = retry_delay(self.retry_base_delay, attempt);
                    tracing::warn!(
                        attempts = attempt.saturating_add(1),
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
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Cancelled,
            error: None,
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
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Cancelled,
            error: None,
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
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Interrupted,
            error: None,
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Interrupted {
            reason,
            payload,
            usage,
        })
    }
}

/// 一次成功采样的结果：响应 + 已经通过 sink 发出的增量。
struct StreamedResponse {
    response: crate::model::ModelResponse,
    text: String,
    reasoning: String,
}

/// 已经 spawn、等待按序收货的工具调用。
struct DispatchedTool {
    call: ToolCall,
    handle: JoinHandle<Result<ToolOutput, ToolError>>,
}

/// 中止还没收尾的工具 task（取消 / 提前收尾时用）。
fn abort_all(dispatched: &VecDeque<DispatchedTool>) {
    for dispatched in dispatched {
        dispatched.handle.abort();
    }
}

/// 在闸门内真正跑一个工具：未知工具与超时都在这里收口。
async fn execute_tool(
    tool: Option<Arc<dyn Tool>>,
    name: String,
    ctx: &ToolCtx,
    args: serde_json::Value,
    timeout: Duration,
) -> Result<ToolOutput, ToolError> {
    let Some(tool) = tool else {
        return Err(ToolError::Failed(format!("未知工具: {name}")));
    };
    match tokio::time::timeout(timeout, tool.call(ctx, args)).await {
        Ok(outcome) => outcome,
        Err(_) => Err(ToolError::Timeout),
    }
}

/// 第 `attempt` 次重试前的等待：`base * 2^attempt`（attempt 从 0 开始）。
///
/// 故意不引随机数依赖：确定性退避对测试友好，而同一个回合里并发重试的采样很少，
/// 指数退避已经够用；指数上限取 2^16，避免溢出成天文数字。
fn retry_delay(base: Duration, attempt: u32) -> Duration {
    base.saturating_mul(1u32 << attempt.min(16))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;
    use crate::approval::{ApprovalBroker, ApprovalDecision, ApprovalError, DenyAllBroker};
    use crate::builtin::{ApprovalGate, SystemPrompt, UsageBudget};
    use crate::cancel::CancelFlag;
    use crate::event::{AgentEvent, AgentScope, AgentStatus};
    use crate::message::ToolCall;
    use crate::middleware::MiddlewareChain;
    use crate::model::{ModelResponse, PieceSink, ScriptedModel};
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

    #[derive(Debug)]
    struct AlwaysApprove;

    #[async_trait]
    impl ApprovalBroker for AlwaysApprove {
        async fn request(
            &self,
            _request: crate::approval::ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            Ok(ApprovalDecision::Approve)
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
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        registry
    }

    /// 可编程的假模型：按脚本返回文本 / 失败，并记录被调用次数。
    #[derive(Debug)]
    enum FakeStep {
        Text(&'static str),
        Fail(ModelError),
        /// 先发一段增量再失败（验证"已发增量不再重试"）。
        DeltaThenFail(ModelError),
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
                Some(FakeStep::Text(text)) => Ok(text_response(text)),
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
                Some(FakeStep::DeltaThenFail(err)) => {
                    sink(StreamPiece::Text("半截".to_owned()));
                    Err(err)
                }
                Some(FakeStep::Fail(err)) => Err(err),
                None => Err(ModelError::Upstream("脚本已耗尽".to_owned())),
            }
        }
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
        let mut registry = ToolRegistry::new();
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

        let outcome = engine.run(&mut ctx).await.unwrap();
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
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

    #[tokio::test]
    async fn failed_tool_does_not_end_the_turn() {
        let tool = Arc::new(FixedTool::new("bad", false));
        let mut registry = ToolRegistry::new();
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

    #[tokio::test]
    async fn approval_gate_denies_and_skips_the_tool() {
        let tool = Arc::new(FixedTool::new("place_order", true));
        let mut registry = ToolRegistry::new();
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
        assert!(matches!(outcome, EngineOutcome::Stopped { .. }));
        assert!(!tool.used(), "被拒绝的工具不能执行");
        assert!(sink.events().iter().any(
            |e| matches!(e, AgentEvent::ApprovalRequested { action, .. } if action == "place_order")
        ));
    }

    #[tokio::test]
    async fn approval_gate_allows_when_broker_approves() {
        let tool = Arc::new(FixedTool::new("place_order", true));
        let mut registry = ToolRegistry::new();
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
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolCallFinished(_))),
            "被中止的工具不该发完成事件"
        );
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
        let mut registry = ToolRegistry::new();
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

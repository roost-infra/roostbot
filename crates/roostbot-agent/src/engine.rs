//! 循环本身：流式、取消、工具超时、审批钩子、用量累计。
//!
//! 不变量（改动时不要破坏）：
//! 1. 每个回合**恰好**一个终态事件（`RunFinished`）；
//! 2. 工具失败不终止回合，而是作为 tool 消息回给模型；
//! 3. 取消是协作式的：在检查点退出并发终态，不靠 drop future；
//! 4. 流式增量只发一次（发出后不再用 `response.text` 重复发）。

use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use crate::cancel::{CancelReason, Cancellation};
use crate::event::{AgentEvent, AgentStatus, ToolOutcome};
use crate::message::Message;
use crate::middleware::{Flow, MiddlewareChain, TurnCtx};
use crate::model::{Model, ModelError, ModelRequest, StreamPiece, Usage};
use crate::tool::{ToolCtx, ToolError, ToolRegistry};

/// 单个工具调用的默认超时。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);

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
    cancellation: Option<Arc<dyn Cancellation>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("tools", &self.tools)
            .field("middlewares", &self.middlewares.names())
            .field("max_steps", &self.max_steps)
            .field("tool_timeout", &self.tool_timeout)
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
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_cancellation(mut self, cancellation: Arc<dyn Cancellation>) -> Self {
        self.cancellation = Some(cancellation);
        self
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
            let mut streamed_text = String::new();
            let mut streamed_reasoning = String::new();
            let stream_result = {
                let mut sink = |piece: StreamPiece| match piece {
                    StreamPiece::Text(text) => {
                        streamed_text.push_str(&text);
                        ctx.emit(AgentEvent::TextDelta { text });
                    }
                    StreamPiece::Reasoning(text) => {
                        streamed_reasoning.push_str(&text);
                        ctx.emit(AgentEvent::Reasoning { text });
                    }
                };
                self.model.stream(&request, &mut sink).await
            };

            let mut response = match stream_result {
                Ok(response) => response,
                Err(err) => {
                    ctx.emit(AgentEvent::RunFinished {
                        status: AgentStatus::Failed,
                        error: Some(err.to_string()),
                    });
                    self.middlewares.after_turn(ctx).await;
                    return Err(EngineError::Model(err));
                }
            };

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

            for call in tool_calls {
                if let Some(reason) = self.cancelled_reason() {
                    return self
                        .finish_cancelled(ctx, format!("已取消（{}）", reason.as_str()), usage)
                        .await;
                }

                // 工具执行前：审批 / 限流 / 工具面校验。
                match self.middlewares.before_tool(ctx, &call).await {
                    Flow::Continue => {}
                    Flow::Stop { reason } => return self.finish_stopped(ctx, reason, usage).await,
                    Flow::Interrupt { reason, payload } => {
                        return self.finish_interrupted(ctx, reason, payload, usage).await;
                    }
                }

                ctx.emit(AgentEvent::ToolCallStarted {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    args: call.args.clone(),
                });

                let tool_ctx = ToolCtx {
                    thread_id: ctx.scope.thread_id,
                    run_id: ctx.scope.run_id,
                    call_id: call.id.clone(),
                };

                let result = match self.tools.get(&call.name) {
                    Some(tool) => {
                        let future = tool.call(&tool_ctx, call.args.clone());
                        match tokio::time::timeout(self.tool_timeout, future).await {
                            Ok(outcome) => outcome,
                            Err(_) => Err(ToolError::Timeout),
                        }
                    }
                    None => Err(ToolError::Failed(format!("未知工具: {}", call.name))),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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
    use crate::model::{ModelResponse, ScriptedModel};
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
}

//! 循环本身。约 150 行，没有图、没有隐式状态。

use std::sync::Arc;

use thiserror::Error;

use crate::event::{AgentEvent, AgentStatus, ToolOutcome};
use crate::message::Message;
use crate::middleware::{Flow, MiddlewareChain, TurnCtx};
use crate::model::{Model, ModelError, ModelRequest};
use crate::tool::{ToolCtx, ToolError, ToolRegistry};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error("超过最大步数 {0}，回合被中止")]
    StepLimit(u32),
    #[error("内部错误: {0}")]
    Internal(String),
}

/// 回合的最终结果。
#[derive(Debug, Clone, PartialEq)]
pub enum EngineOutcome {
    /// 正常结束。
    Completed { text: String },
    /// 被中间件要求停止。
    Stopped { reason: String },
    /// 等待人工确认。
    Interrupted {
        reason: String,
        payload: serde_json::Value,
    },
}

#[derive(Debug)]
pub struct Engine {
    model: Arc<dyn Model>,
    tools: Arc<ToolRegistry>,
    middlewares: MiddlewareChain,
    max_steps: u32,
}

impl Engine {
    #[must_use]
    pub const fn new(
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
        }
    }

    /// 跑一个回合。
    ///
    /// 不变量：
    /// 1. 无论成功、失败、中断，都恰好发出一个终态事件（`RunEnd` 或 `Interrupt`）；
    /// 2. 工具错误不会让回合失败，而是作为 tool 消息回给模型；
    /// 3. 超过 `max_steps` 视为失败。
    pub async fn run(&self, ctx: &mut TurnCtx<'_>) -> Result<EngineOutcome, EngineError> {
        ctx.emit(AgentEvent::RunStarted);

        if let Flow::Stop { reason } = self.middlewares.before_turn(ctx).await {
            ctx.emit(AgentEvent::RunFinished {
                status: AgentStatus::Cancelled,
                error: None,
            });
            self.middlewares.after_turn(ctx).await;
            return Ok(EngineOutcome::Stopped { reason });
        }

        let mut last_text = String::new();

        for step in 0..self.max_steps {
            ctx.step = step;

            let mut request = ModelRequest {
                system: None,
                messages: ctx.messages.clone(),
                tools: self.tools.specs(),
                temperature: None,
                max_output_tokens: None,
            };

            match self.middlewares.before_model(ctx, &mut request).await {
                Flow::Continue => {}
                Flow::Stop { reason } => return self.finish_stopped(ctx, reason).await,
                Flow::Interrupt { reason, payload } => {
                    return self.finish_interrupted(ctx, reason, payload).await;
                }
            }

            let mut response = match self.model.complete(&request).await {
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

            if let Some(reasoning) = response.reasoning.clone() {
                ctx.emit(AgentEvent::Reasoning { text: reasoning });
            }
            if let Some(text) = response.text.clone()
                && !text.is_empty()
            {
                ctx.emit(AgentEvent::TextDelta { text: text.clone() });
                last_text.push_str(&text);
            }

            let tool_calls = response.tool_calls.clone();
            ctx.messages.push(Message::assistant(
                response.text.clone().unwrap_or_default(),
                tool_calls.clone(),
            ));

            match self.middlewares.after_model(ctx, &mut response).await {
                Flow::Continue => {}
                Flow::Stop { reason } => return self.finish_stopped(ctx, reason).await,
                Flow::Interrupt { reason, payload } => {
                    return self.finish_interrupted(ctx, reason, payload).await;
                }
            }

            if tool_calls.is_empty() {
                ctx.emit(AgentEvent::RunFinished {
                    status: AgentStatus::Completed,
                    error: None,
                });
                self.middlewares.after_turn(ctx).await;
                return Ok(EngineOutcome::Completed { text: last_text });
            }

            for call in tool_calls {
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
                    Some(tool) => tool.call(&tool_ctx, call.args.clone()).await,
                    None => Err(ToolError::Failed(format!("未知工具: {}", call.name))),
                };

                match result {
                    Ok(output) => {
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
                            return self.finish_stopped(ctx, reason).await;
                        }
                    }
                    Err(err) => {
                        ctx.emit(AgentEvent::ToolCallFinished(ToolOutcome {
                            call_id: call.id.clone(),
                            ok: false,
                            preview: err.to_string(),
                        }));
                        // 工具失败不终止回合：把它作为结果回给模型，由模型决定下一步。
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
    ) -> Result<EngineOutcome, EngineError> {
        ctx.emit(AgentEvent::RunFinished {
            status: AgentStatus::Cancelled,
            error: None,
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Stopped { reason })
    }

    async fn finish_interrupted(
        &self,
        ctx: &mut TurnCtx<'_>,
        reason: String,
        payload: serde_json::Value,
    ) -> Result<EngineOutcome, EngineError> {
        ctx.emit(AgentEvent::Interrupted {
            reason: reason.clone(),
            payload: payload.clone(),
        });
        self.middlewares.after_turn(ctx).await;
        Ok(EngineOutcome::Interrupted { reason, payload })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use roostbot_core::RunId;
    use serde_json::json;

    use super::*;
    use crate::event::{AgentEvent, AgentScope, AgentStatus};
    use crate::message::ToolCall;
    use crate::middleware::Middleware;
    use crate::model::{ModelResponse, ScriptedModel};
    use crate::sink::MemorySink;
    use crate::tool::{ToolOutput, ToolSpec};

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct AddArgs {
        a: i64,
        b: i64,
    }

    #[derive(Debug)]
    struct Add;

    #[async_trait::async_trait]
    impl crate::tool::Tool for Add {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<AddArgs>("add", "两数相加")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            let parsed: AddArgs =
                serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
            Ok(ToolOutput::text((parsed.a + parsed.b).to_string()))
        }
    }

    #[tokio::test]
    async fn runs_tool_then_finishes() {
        let model = ScriptedModel::new(vec![
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "add".into(),
                    args: json!({"a": 2, "b": 3}),
                }],
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("5".into()),
                ..ModelResponse::default()
            },
        ]);

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Add));

        let engine = Engine::new(
            Arc::new(model),
            Arc::new(registry),
            MiddlewareChain::new(),
            8,
        );

        let sink = MemorySink::default();
        let thread_id = roostbot_core::ThreadId::now();
        let run_id = RunId::now();
        let mut ctx = TurnCtx::new(
            AgentScope::root(thread_id, run_id),
            vec![Message::user("2+3?")],
            &sink,
        );

        let outcome = engine.run(&mut ctx).await.expect("回合应成功");
        assert_eq!(outcome, EngineOutcome::Completed { text: "5".into() });

        let events = sink.events();
        assert!(matches!(events.first(), Some(AgentEvent::RunStarted)));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                ..
            })
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolCallStarted { name, .. } if name == "add"))
        );
    }

    #[derive(Debug)]
    struct Gate;

    #[async_trait::async_trait]
    impl Middleware for Gate {
        fn name(&self) -> &'static str {
            "gate"
        }

        async fn after_model(&self, _ctx: &mut TurnCtx<'_>, response: &mut ModelResponse) -> Flow {
            if response.tool_calls.iter().any(|c| c.name == "place_order") {
                return Flow::Interrupt {
                    reason: "需要确认下单".into(),
                    payload: json!({"call": "place_order"}),
                };
            }
            Flow::Continue
        }
    }

    #[tokio::test]
    async fn middleware_can_interrupt() {
        let model = ScriptedModel::new(vec![ModelResponse {
            tool_calls: vec![ToolCall {
                id: "o1".into(),
                name: "place_order".into(),
                args: json!({}),
            }],
            ..ModelResponse::default()
        }]);

        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(Gate));

        let engine = Engine::new(Arc::new(model), Arc::new(ToolRegistry::new()), chain, 4);

        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(roostbot_core::ThreadId::now(), RunId::now()),
            vec![Message::user("buy")],
            &sink,
        );

        let outcome = engine.run(&mut ctx).await.expect("中断不是错误");
        assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
        assert!(matches!(
            sink.events().last(),
            Some(AgentEvent::Interrupted { .. })
        ));
    }
}

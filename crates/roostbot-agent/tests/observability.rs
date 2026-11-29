//! 可观测性回归：`model.call` / `tool.call` span 会被创建，且**不改变回合行为**。
//!
//! 为什么单独放集成测试：span 捕获要装全局 subscriber（进程级），集成测试每个文件
//! 是独立二进制，不会把引擎单测里的日志吞掉，也不会互相抢全局默认。
//!
//! 这里不验证 Prometheus 输出（那需要把 OTel exporter 拉进来）；指标句柄用
//! [`Telemetry::disabled`]，同时覆盖"未接入时 no-op、不 panic"这条纪律。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::event::{AgentEvent, AgentScope};
use roostbot_agent::middleware::{MiddlewareChain, TurnCtx};
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_agent::sink::MemorySink;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_agent::{Engine, EngineOutcome, Message, ToolCall};
use roostbot_core::{RunId, ThreadId};
use roostbot_telemetry::Telemetry;
use serde_json::json;

// ---------------------------------------------------------------- span 捕获

/// 进程内的 span 名序列（集成测试二进制私有）。
static SPANS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static NEXT_SPAN_ID: AtomicU64 = AtomicU64::new(1);

struct SpanRecorder;

impl tracing::Subscriber for SpanRecorder {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        if let Ok(mut spans) = SPANS.lock() {
            spans.push(span.metadata().name().to_owned());
        }
        tracing::span::Id::from_u64(NEXT_SPAN_ID.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {}

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

fn install_span_recorder() {
    // 一个测试二进制只装一次；重复调用（多测试共享）返回的 Err 可安全忽略。
    let _ = tracing::subscriber::set_global_default(SpanRecorder);
}

fn spans_named(name: &str) -> usize {
    SPANS.lock().map_or(0, |spans| {
        spans.iter().filter(|span| span.as_str() == name).count()
    })
}

// ---------------------------------------------------------------- 测试工具

fn text(text: &str) -> ModelResponse {
    ModelResponse {
        text: Some(text.to_owned()),
        usage: Usage::default(),
        ..ModelResponse::default()
    }
}

fn tool_calls(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        tool_calls: calls,
        usage: Usage::default(),
        ..ModelResponse::default()
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args: json!({}),
    }
}

#[derive(Debug)]
struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<serde_json::Value>("echo", "测试工具")
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

#[derive(Debug)]
struct FailingTool;

#[async_trait]
impl Tool for FailingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<serde_json::Value>("fail", "必失败工具")
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Failed("boom".to_owned()))
    }
}

#[derive(Debug)]
struct HangingTool;

#[async_trait]
impl Tool for HangingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<serde_json::Value>("hang", "永远不返回的工具")
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(ToolOutput::text("never"))
    }
}

/// 先失败（可重试）再成功的模型：覆盖 `stream_with_retry` 的 retry 分支。
#[derive(Debug)]
struct FlakyModel {
    failures_left: Mutex<u32>,
}

#[async_trait]
impl Model for FlakyModel {
    fn label(&self) -> Option<&str> {
        Some("test-model")
    }

    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        let mut failures_left = self.failures_left.lock().expect("锁未被毒化");
        if *failures_left > 0 {
            *failures_left -= 1;
            return Err(ModelError::Upstream("网络抖动".to_owned()));
        }
        Ok(text("ok"))
    }
}

fn registry(tools: Vec<Arc<dyn Tool>>) -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool);
    }
    Arc::new(registry)
}

fn engine_with(model: Arc<dyn Model>, registry: Arc<ToolRegistry>, telemetry: Telemetry) -> Engine {
    Engine::new(model, registry, MiddlewareChain::new(), 8).with_telemetry(telemetry)
}

async fn run(engine: &Engine, prompt: &str) -> (EngineOutcome, Vec<AgentEvent>) {
    let sink = MemorySink::default();
    let mut ctx = TurnCtx::new(
        AgentScope::root(ThreadId::now(), RunId::now()),
        vec![Message::user(prompt)],
        &sink,
    );
    let outcome = engine.run(&mut ctx).await.expect("回合必须正常收尾");
    (outcome, sink.events())
}

// ---------------------------------------------------------------- 用例

/// 一个测试跑完三种路径，避免多个测试并发抢全局 subscriber / 互相污染 span 计数。
#[tokio::test]
async fn spans_and_metrics_do_not_change_turn_behavior() {
    install_span_recorder();

    // 1) 成功工具调用：模型 / 工具 span 都出现，回合结果与接入前一致。
    let model = Arc::new(roostbot_agent::ScriptedModel::new(vec![
        tool_calls(vec![call("call-1", "echo")]),
        text("done"),
    ]));
    let engine = engine_with(
        model,
        registry(vec![Arc::new(EchoTool)]),
        Telemetry::disabled(),
    );
    let (outcome, events) = run(&engine, "hi").await;
    assert!(matches!(outcome, EngineOutcome::Completed { .. }));
    assert!(
        spans_named("tool.call") >= 1,
        "一次工具调用应该有一个 tool.call span"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCallFinished(outcome) if outcome.ok
        )),
        "工具成功结果必须照常发出"
    );

    // 2) 失败 + 超时：指标打点走 no-op 句柄不 panic，工具结果语义不变。
    let model = Arc::new(roostbot_agent::ScriptedModel::new(vec![
        tool_calls(vec![call("call-fail", "fail"), call("call-hang", "hang")]),
        text("done"),
    ]));
    let engine = engine_with(
        model,
        registry(vec![Arc::new(FailingTool), Arc::new(HangingTool)]),
        Telemetry::disabled(),
    )
    .with_tool_timeout(Duration::from_millis(100));
    let (outcome, events) = run(&engine, "hi").await;
    assert!(matches!(outcome, EngineOutcome::Completed { .. }));
    let failed = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::ToolCallFinished(outcome) if !outcome.ok))
        .count();
    assert_eq!(failed, 2, "失败与超时都作为失败结果回给模型");

    // 3) 可重试失败：重试分支记录 model_retries_total（disabled = no-op）后仍然成功。
    let retry_engine = engine_with(
        Arc::new(FlakyModel {
            failures_left: Mutex::new(1),
        }),
        registry(Vec::new()),
        Telemetry::disabled(),
    )
    .with_max_model_retries(1)
    .with_retry_base_delay(Duration::from_millis(1));
    let (outcome, _events) = run(&retry_engine, "hi").await;
    assert!(matches!(outcome, EngineOutcome::Completed { .. }));

    // span 数量是累计值：2 次普通采样 + 2 次工具调用 + 2 次重试采样。
    assert!(
        spans_named("model.call") >= 4,
        "每次上游请求（含重试）都要有 model.call span，实际 {:?}",
        spans_named("model.call")
    );
    assert!(
        spans_named("tool.call") >= 3,
        "三次工具调用各一个 tool.call span，实际 {:?}",
        spans_named("tool.call")
    );
}

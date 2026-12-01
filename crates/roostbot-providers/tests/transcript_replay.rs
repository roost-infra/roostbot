//! Transcript 回放的端到端链路：`Model` 回放 → 引擎事件 → 线上 items / 帧。
//!
//! 全程不碰网络：模型来自 `contract/transcripts/*.json`，工具是进程内的确定性
//! 假实现。CI 的 `replay` job 直接跑这个测试目标（不需要任何 API key）。
//!
//! 三条关键链路：
//! 1. `normal-turn`：一次模型调用，落一条 `agent_message`；
//! 2. `tool-call`：模型发起工具调用 → 工具结果 → 再调模型收尾（items 成对）；
//! 3. `approval-interrupt`：需要审批的调用让回合**终态中断**，不执行工具。
//!
//! 重新录制（改了 prompt / 工具 / 流程后）：
//!
//! ```bash
//! cargo test -p roostbot-providers --test transcript_replay \
//!   regenerate_transcripts -- --ignored --nocapture
//! ```
//!
//! 录制用 `ScriptedModel` 而不是真实 provider：这里要固定的是**引擎行为**，
//! 真实录制走 `ROOSTBOT_MODEL_MODE=record`（见 README）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_agent::approval::DenyAllBroker;
use roostbot_agent::builtin::ApprovalGate;
use roostbot_agent::engine::{Engine, EngineOutcome};
use roostbot_agent::event::{AgentEvent, AgentEventRecord, AgentScope};
use roostbot_agent::message::{Message, Role, ToolCall};
use roostbot_agent::middleware::{MiddlewareChain, TurnCtx};
use roostbot_agent::model::{ModelResponse, ScriptedModel, Usage};
use roostbot_agent::sink::MemorySink;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemKind, ItemStatus, TurnStatus};
use roostbot_protocol::notification::{Frame, Notification};
use roostbot_providers::{RecordingModel, Transcript, TranscriptModel};
use roostbot_wire::WireMapper;
use serde_json::json;

// ------------------------------------------------------------------ fixtures

const NORMAL_PROMPT: &str = "你好，介绍一下你自己";
const NORMAL_TEXT: &str = "你好！我是 roostbot 的测试回合，回放内容与网络无关。";

const TOOL_PROMPT: &str = "读一下 notes.txt";
const TOOL_OUTPUT: &str = "第一行：hello transcript";
const TOOL_FINAL_TEXT: &str = "文件里只有一行：hello transcript。";

const APPROVAL_PROMPT: &str = "帮我改 a.txt";
const APPROVAL_OUTPUT: &str = "written（回放里不应执行）";

fn transcript_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contract/transcripts")
}

fn model_for(name: &str) -> TranscriptModel {
    let path = transcript_dir().join(format!("{name}.json"));
    TranscriptModel::from_path(&path, name)
        .unwrap_or_else(|err| panic!("contract/transcripts 里的 {name} 必须存在: {err}"))
}

fn read_file_spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".to_owned(),
        description: "读取工作区文件（回放测试用）".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
    }
}

fn write_file_spec() -> ToolSpec {
    ToolSpec {
        name: "write_file".to_owned(),
        description: "写工作区文件（回放测试用）".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"]
        }),
    }
}

#[derive(Debug)]
struct FixtureTool {
    spec: ToolSpec,
    output: String,
    calls: Mutex<u64>,
}

impl FixtureTool {
    fn new(spec: ToolSpec, output: &str) -> Arc<Self> {
        Arc::new(Self {
            spec,
            output: output.to_owned(),
            calls: Mutex::new(0),
        })
    }

    fn calls(&self) -> u64 {
        *self.calls.lock().expect("锁未被毒化")
    }
}

#[async_trait]
impl Tool for FixtureTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        *self.calls.lock().expect("锁未被毒化") += 1;
        Ok(ToolOutput::text(self.output.clone()))
    }
}

fn registry(tool: Arc<FixtureTool>) -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    registry.register(tool);
    Arc::new(registry)
}

// -------------------------------------------------------------------- 驱动

fn scope() -> AgentScope {
    AgentScope::root(ThreadId::now(), RunId::now())
}

async fn run(engine: &Engine, prompt: &str) -> (EngineOutcome, Vec<AgentEvent>, Vec<Message>) {
    let sink = MemorySink::default();
    let mut ctx = TurnCtx::new(scope(), vec![Message::user(prompt)], &sink);
    let outcome = engine.run(&mut ctx).await.expect("回合必须有终态");
    (outcome, sink.events(), ctx.messages)
}

fn frames_from(events: &[AgentEvent]) -> Vec<Frame> {
    let mut mapper = WireMapper::new(scope(), TurnId::now());
    let mut frames = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let seq = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        frames.extend(mapper.push(&AgentEventRecord::new(seq, event.clone())));
    }
    frames
}

/// 按 item id upsert，得到"落库后的 items"。
fn items_from(frames: &[Frame]) -> Vec<Item> {
    let mut stored: Vec<Item> = Vec::new();
    for frame in frames {
        let item = match &frame.notification {
            Notification::ItemStarted { item }
            | Notification::ItemUpdated { item }
            | Notification::ItemCompleted { item } => item.clone(),
            Notification::ItemDelta { .. }
            | Notification::Heartbeat { .. }
            | Notification::InboxSpliced { .. }
            | Notification::TurnStarted { .. }
            // issue #122：`retry` 是恢复建议，不是历史事实；不进 items。
            | Notification::Retry { .. }
            // issue #187：降级是回合内的事实，不是历史 item（与 `retry` 同口径）。
            | Notification::ModelFallback { .. }
            | Notification::Provenance(_)
            | Notification::TurnCompleted { .. }
            // issue #180：workflow 生命周期帧不进 chat items。
            | Notification::WorkflowStarted { .. }
            | Notification::WorkflowStepStarted { .. }
            | Notification::WorkflowStepDone { .. }
            | Notification::WorkflowLog { .. }
            | Notification::WorkflowCompleted { .. }
            | Notification::WorkflowFailed { .. }
            | Notification::WorkflowCancelled { .. }
            // issue #306：子代理卡片帧只在父 run 的 SSE 上，不是历史 item
            // （子代理的真相在子线程历史里）。
            | Notification::SubAgentStarted { .. }
            | Notification::SubAgentToolCall { .. }
            | Notification::SubAgentToolResult { .. }
            | Notification::SubAgentMessage { .. }
            | Notification::SubAgentStatus { .. }
            | Notification::SubAgentDone { .. } => continue,
        };
        if let Some(existing) = stored.iter_mut().find(|stored| stored.id == item.id) {
            *existing = item;
        } else {
            stored.push(item);
        }
    }
    stored
}

fn notification_types(frames: &[Frame]) -> Vec<&'static str> {
    frames
        .iter()
        .map(|frame| frame.notification.type_name())
        .collect()
}

fn streamed_text(frames: &[Frame]) -> String {
    frames
        .iter()
        .filter_map(|frame| match &frame.notification {
            Notification::ItemDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

fn item_types(items: &[Item]) -> Vec<&'static str> {
    items.iter().map(|item| item.kind.type_name()).collect()
}

fn completed_turn(frames: &[Frame]) -> (&TurnStatus, Usage) {
    frames
        .iter()
        .find_map(|frame| match &frame.notification {
            Notification::TurnCompleted { status, usage, .. } => {
                Some((status, usage.clone().expect("turn_completed 必须带 usage")))
            }
            _ => None,
        })
        .expect("每个回合恰好一条 turn_completed")
}

// ---------------------------------------------------------------- 1. 普通回合

#[tokio::test]
async fn normal_turn_replays_offline_and_lands_one_agent_message() {
    let engine = Engine::new(
        Arc::new(model_for("normal-turn")),
        Arc::new(ToolRegistry::new()),
        MiddlewareChain::new(),
        4,
    );
    let (outcome, events, messages) = run(&engine, NORMAL_PROMPT).await;

    let EngineOutcome::Completed { text, usage } = outcome else {
        panic!("普通回合应正常完成，得到 {outcome:?}");
    };
    assert_eq!(text, NORMAL_TEXT);
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 18);
    assert_eq!(usage.cache_read_tokens, 64);
    assert_eq!(usage.steps, 1, "一次模型调用 = 一步");
    assert_eq!(
        messages.len(),
        2,
        "普通回合只有 user + assistant: {messages:?}"
    );
    assert_eq!(messages[1].role, Role::Assistant);

    let frames = frames_from(&events);
    let types = notification_types(&frames);
    assert_eq!(types.first(), Some(&"turn_started"));
    assert_eq!(types.last(), Some(&"turn_completed"));
    assert_eq!(streamed_text(&frames), NORMAL_TEXT);
    let (status, turn_usage) = completed_turn(&frames);
    assert_eq!(status, &TurnStatus::Completed);
    assert_eq!(turn_usage, usage);

    // 帧形状：item_delta 带所属 item 的类型名；turn_completed 带派生字段。
    let delta = frames
        .iter()
        .find_map(|frame| match &frame.notification {
            Notification::ItemDelta { kind, .. } => Some(kind.as_str()),
            _ => None,
        })
        .expect("流式正文必须有 item_delta");
    assert_eq!(delta, "agent_message");
    let completed = frames
        .iter()
        .find(|frame| matches!(frame.notification, Notification::TurnCompleted { .. }))
        .expect("有 turn_completed");
    let completed_json = serde_json::to_value(completed).unwrap();
    assert_eq!(completed_json["type"], "turn_completed");
    assert_eq!(completed_json["status"], "completed");
    assert_eq!(completed_json["usage"]["input_tokens"], 120);
    assert_eq!(completed_json["token_totals"]["output_tokens"], 18);

    // items 形状：一条 completed 的 agent_message。
    let items = items_from(&frames);
    assert_eq!(item_types(&items), ["agent_message"]);
    let ItemKind::AgentMessage { text } = &items[0].kind else {
        panic!("应落一条 agent_message");
    };
    assert_eq!(text, NORMAL_TEXT);
    assert_eq!(items[0].status, ItemStatus::Completed);
    let item_json = serde_json::to_value(&items[0]).unwrap();
    assert_eq!(item_json["type"], "agent_message");
    assert_eq!(item_json["text"], NORMAL_TEXT);
    assert_eq!(item_json["status"], "completed");
}

// ---------------------------------------------------------------- 2. 工具调用

#[tokio::test]
async fn tool_call_replays_offline_and_lands_paired_tool_items() {
    let tool = FixtureTool::new(read_file_spec(), TOOL_OUTPUT);
    let engine = Engine::new(
        Arc::new(model_for("tool-call")),
        registry(tool.clone()),
        MiddlewareChain::new(),
        8,
    );
    let (outcome, events, messages) = run(&engine, TOOL_PROMPT).await;

    let EngineOutcome::Completed { text, usage } = outcome else {
        panic!("工具回合应正常完成，得到 {outcome:?}");
    };
    assert_eq!(text, TOOL_FINAL_TEXT);
    assert_eq!(tool.calls(), 1, "回放也要真的执行工具");
    assert_eq!(usage.steps, 2, "工具前 + 工具后各一次模型调用");
    assert_eq!(usage.input_tokens, 200 + 260);
    assert_eq!(usage.output_tokens, 24 + 12);
    assert_eq!(usage.cache_read_tokens, 128);

    // 实时上下文：assistant(tool_calls) → tool → assistant(text)。
    assert_eq!(messages.len(), 4, "{messages:?}");
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].tool_calls.len(), 1);
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_read_1"));
    assert_eq!(messages[3].role, Role::Assistant);

    let frames = frames_from(&events);
    let items = items_from(&frames);
    assert_eq!(
        item_types(&items),
        ["tool_call", "tool_result", "agent_message"],
        "工具调用与结果必须成对，且按调用顺序落 item"
    );
    let ItemKind::ToolCall {
        call_id,
        name,
        args,
    } = &items[0].kind
    else {
        panic!("第一条应是 tool_call");
    };
    assert_eq!(call_id, "call_read_1");
    assert_eq!(name, "read_file");
    assert_eq!(args, &json!({"path": "notes.txt"}));
    let ItemKind::ToolResult {
        call_id,
        ok,
        preview,
        ..
    } = &items[1].kind
    else {
        panic!("第二条应是 tool_result");
    };
    assert_eq!(call_id, "call_read_1");
    assert!(*ok);
    assert_eq!(preview, TOOL_OUTPUT);
    let ItemKind::AgentMessage { text } = &items[2].kind else {
        panic!("最后一条应是 agent_message");
    };
    assert_eq!(text, TOOL_FINAL_TEXT);

    let (status, turn_usage) = completed_turn(&frames);
    assert_eq!(status, &TurnStatus::Completed);
    assert_eq!(turn_usage, usage);
}

// ------------------------------------------------------------- 3. 审批中断

#[tokio::test]
async fn approval_interrupt_replays_offline_without_executing_the_tool() {
    let tool = FixtureTool::new(write_file_spec(), APPROVAL_OUTPUT);
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        Arc::new(DenyAllBroker),
        ["write_file".to_owned()],
    )));
    let engine = Engine::new(
        Arc::new(model_for("approval-interrupt")),
        registry(tool.clone()),
        chain,
        4,
    );
    let (outcome, events, messages) = run(&engine, APPROVAL_PROMPT).await;

    let EngineOutcome::Interrupted {
        reason,
        payload,
        usage,
    } = outcome
    else {
        panic!("需要审批应让回合终态中断，得到 {outcome:?}");
    };
    assert_eq!(reason, "tool_approval");
    assert_eq!(payload["action"], "write_file");
    assert_eq!(payload["tool_call_id"], "call_write_1");
    assert_eq!(payload["action_requests"].as_array().map(Vec::len), Some(1));
    assert_eq!(usage.steps, 1);
    assert_eq!(tool.calls(), 0, "审批前工具绝不能执行");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolCallStarted { .. })),
        "中断发生在任何 ToolCallStarted 之前"
    );
    assert_eq!(messages.len(), 2, "user + assistant(tool_calls)");

    let frames = frames_from(&events);
    let types = notification_types(&frames);
    assert_eq!(types.first(), Some(&"turn_started"));
    assert_eq!(types.last(), Some(&"turn_completed"));
    assert_eq!(
        types
            .iter()
            .filter(|type_name| **type_name == "item_started")
            .count(),
        1,
        "只应有一条审批卡片的 item_started: {types:?}"
    );

    let items = items_from(&frames);
    assert_eq!(item_types(&items), ["approval_request"]);
    let ItemKind::ApprovalRequest {
        action,
        tool_call_id,
        decision,
        payload,
        ..
    } = &items[0].kind
    else {
        panic!("应落一条 approval_request");
    };
    assert_eq!(action, "write_file");
    assert_eq!(tool_call_id.as_deref(), Some("call_write_1"));
    assert!(decision.is_none(), "待决卡片不能带结论");
    assert_eq!(payload, &json!({"path": "a.txt", "content": "hi"}));

    let (status, turn_usage) = completed_turn(&frames);
    assert_eq!(status, &TurnStatus::Interrupted);
    assert_eq!(turn_usage, usage);
}

// ------------------------------------------------------------ transcript 完整

#[test]
fn committed_transcripts_cover_the_three_flows() {
    for (name, calls) in [
        ("normal-turn", 1),
        ("tool-call", 2),
        ("approval-interrupt", 1),
    ] {
        let path = transcript_dir().join(format!("{name}.json"));
        let transcript = Transcript::from_path(&path, name)
            .unwrap_or_else(|err| panic!("{name} 必须可读: {err}"));
        assert_eq!(transcript.name, name);
        assert_eq!(transcript.len(), calls, "{name} 的模型调用数");
        assert!(!transcript.is_empty());
    }
}

// ---------------------------------------------------------------- 录制命令

/// `--ignored` 的手动录制入口：用 `ScriptedModel` 生成三份提交到仓库的 transcript。
///
/// 为什么不用真实 provider：这三份 fixture 固定的是**引擎 → 请求 → items**
/// 的行为；真实 provider 的录制由 `ROOSTBOT_MODEL_MODE=record` 负责。
#[tokio::test]
#[ignore = "录制命令：cargo test -p roostbot-providers --test transcript_replay regenerate_transcripts -- --ignored"]
async fn regenerate_transcripts() {
    std::fs::create_dir_all(transcript_dir()).expect("创建 contract/transcripts");

    let normal = record_flow(
        "normal-turn",
        vec![text_response(NORMAL_TEXT, usage(120, 18, 64))],
        Arc::new(ToolRegistry::new()),
        MiddlewareChain::new(),
        NORMAL_PROMPT,
    )
    .await;
    assert_eq!(normal.len(), 1);

    let tool = record_flow(
        "tool-call",
        vec![
            tool_response(
                ToolCall {
                    id: "call_read_1".to_owned(),
                    name: "read_file".to_owned(),
                    args: json!({"path": "notes.txt"}),
                },
                usage(200, 24, 0),
            ),
            text_response(TOOL_FINAL_TEXT, usage(260, 12, 128)),
        ],
        registry(FixtureTool::new(read_file_spec(), TOOL_OUTPUT)),
        MiddlewareChain::new(),
        TOOL_PROMPT,
    )
    .await;
    assert_eq!(tool.len(), 2);

    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        Arc::new(DenyAllBroker),
        ["write_file".to_owned()],
    )));
    let approval = record_flow(
        "approval-interrupt",
        vec![tool_response(
            ToolCall {
                id: "call_write_1".to_owned(),
                name: "write_file".to_owned(),
                args: json!({"path": "a.txt", "content": "hi"}),
            },
            usage(180, 20, 0),
        )],
        registry(FixtureTool::new(write_file_spec(), APPROVAL_OUTPUT)),
        chain,
        APPROVAL_PROMPT,
    )
    .await;
    assert_eq!(approval.len(), 1);

    println!(
        "已写入 {} 份 transcript 到 {}",
        3,
        transcript_dir().display()
    );
}

fn usage(input_tokens: u64, output_tokens: u64, cache_read_tokens: u64) -> Usage {
    Usage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        ..Usage::default()
    }
}

fn text_response(text: &str, usage: Usage) -> ModelResponse {
    ModelResponse {
        text: Some(text.to_owned()),
        usage,
        finish_reason: Some("stop".to_owned()),
        ..ModelResponse::default()
    }
}

fn tool_response(call: ToolCall, usage: Usage) -> ModelResponse {
    ModelResponse {
        tool_calls: vec![call],
        usage,
        finish_reason: Some("tool_calls".to_owned()),
        ..ModelResponse::default()
    }
}

async fn record_flow(
    name: &str,
    responses: Vec<ModelResponse>,
    tools: Arc<ToolRegistry>,
    chain: MiddlewareChain,
    prompt: &str,
) -> Transcript {
    let path = transcript_dir().join(format!("{name}.json"));
    let recorder = Arc::new(RecordingModel::create(
        Arc::new(ScriptedModel::new(responses)),
        name,
        &path,
    ));
    let engine = Engine::new(recorder.clone(), tools, chain, 8);
    let sink = MemorySink::default();
    let mut ctx = TurnCtx::new(scope(), vec![Message::user(prompt)], &sink);
    engine
        .run(&mut ctx)
        .await
        .unwrap_or_else(|err| panic!("录制 {name} 时回合失败: {err}"));
    recorder.transcript()
}

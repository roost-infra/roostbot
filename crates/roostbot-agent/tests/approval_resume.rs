//! 审批的**终态中断 + 续跑**（替代"阻塞等待 300s"）。
//!
//! 端到端口径与线上一致：引擎事件 → [`WireMapper`]（线上 item）→
//! [`HistoryProjection::project`]（下一回合的模型上下文）。
//!
//! 三条不变量：
//! 1. 需要审批时回合**立刻**以 `Interrupted` 收尾，不执行工具、不产生 `ToolCall` item；
//! 2. 作答后的续跑回合把这次调用**物化**成 `ToolCall` + `ToolResult` 成对，
//!    并且不追加 user 消息（不伪造用户输入）；
//! 3. `project()` 出来的消息里，每个 `assistant.tool_calls[*].id` 都有对应的
//!    `role=tool` 消息——中断/拒绝/工具不在工具面都不能破例。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use roostbot_agent::approval::{
    ApprovalBroker, ApprovalDecision, ApprovalError, ApprovalRequest, DenyAllBroker,
};
use roostbot_agent::builtin::ApprovalGate;
use roostbot_agent::engine::{CompletedCall, Engine, EngineOutcome, ResumeCall};
use roostbot_agent::event::{AgentEvent, AgentEventRecord, AgentScope};
use roostbot_agent::message::{Message, Role, ToolCall};
use roostbot_agent::middleware::{Flow, Middleware, MiddlewareChain, TurnCtx};
use roostbot_agent::model::{ModelResponse, ScriptedModel, Usage};
use roostbot_agent::sink::MemorySink;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_protocol::notification::Notification;
use roostbot_store::thread::{HistoryProjection, ProjectionPolicy};
use roostbot_wire::WireMapper;
use serde_json::json;

// ---------------------------------------------------------------- 工具与假模型

/// 记录是否真的被执行的工具。
#[derive(Debug, Default)]
struct CountingTool {
    used: AtomicBool,
}

#[async_trait]
impl Tool for CountingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<serde_json::Value>("write_file", "写文件（测试用）")
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        self.used.store(true, Ordering::SeqCst);
        Ok(ToolOutput::text("written"))
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args: json!({"path": "a.txt"}),
    }
}

fn calls(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        tool_calls: calls,
        usage: Usage::default(),
        ..ModelResponse::default()
    }
}

fn text(text: &str) -> ModelResponse {
    ModelResponse {
        text: Some(text.to_owned()),
        usage: Usage::default(),
        ..ModelResponse::default()
    }
}

fn registry(tool: Arc<dyn Tool>) -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    registry.register(tool);
    Arc::new(registry)
}

// ---------------------------------------------------------------- 审批 broker

/// 只记录 `open` 的 broker：**阻塞请求一律 panic**（终态中断路径不许等）。
#[derive(Debug, Default)]
struct RecordingBroker {
    opened: Mutex<Vec<ApprovalRequest>>,
    /// 非空 = `open` 返回错误（测试"落不了行就不要留悬空卡片"）。
    fail: Option<String>,
}

impl RecordingBroker {
    fn opened(&self) -> Vec<ApprovalRequest> {
        self.opened.lock().expect("锁未被毒化").clone()
    }

    fn failing(reason: &str) -> Self {
        Self {
            opened: Mutex::new(Vec::new()),
            fail: Some(reason.to_owned()),
        }
    }
}

#[async_trait]
impl ApprovalBroker for RecordingBroker {
    async fn request(&self, _request: ApprovalRequest) -> Result<ApprovalDecision, ApprovalError> {
        panic!("终态中断路径不得阻塞等待作答");
    }

    async fn open(&self, request: &ApprovalRequest) -> Result<(), ApprovalError> {
        if let Some(reason) = &self.fail {
            return Err(ApprovalError::Unavailable(reason.clone()));
        }
        self.opened
            .lock()
            .expect("锁未被毒化")
            .push(request.clone());
        Ok(())
    }
}

// ------------------------------------------------------------- 事件 → items

fn persistable(notification: &Notification) -> Option<Item> {
    match notification {
        Notification::ItemStarted { item }
        | Notification::ItemUpdated { item }
        | Notification::ItemCompleted { item } => Some(item.clone()),
        Notification::ItemDelta { .. }
        | Notification::TurnStarted { .. }
        | Notification::Heartbeat { .. }
        | Notification::InboxSpliced { .. }
        | Notification::Retry { .. }
        // issue #187：降级是回合内的事件，不进 items（与 `retry` 同口径）。
        | Notification::ModelFallback { .. }
        | Notification::Provenance(_)
        | Notification::WorkflowStarted { .. }
        | Notification::WorkflowStepStarted { .. }
        | Notification::WorkflowStepDone { .. }
        | Notification::WorkflowLog { .. }
        | Notification::WorkflowCompleted { .. }
        | Notification::WorkflowFailed { .. }
        | Notification::WorkflowCancelled { .. }
        // issue #306：`subagent_*` 是父 run 上的传输层卡片帧，不是历史 item
        // （子代理的真相在子线程历史里）。
        | Notification::SubAgentStarted { .. }
        | Notification::SubAgentToolCall { .. }
        | Notification::SubAgentToolResult { .. }
        | Notification::SubAgentMessage { .. }
        | Notification::SubAgentStatus { .. }
        | Notification::SubAgentDone { .. }
        | Notification::TurnCompleted { .. } => None,
    }
}

/// 把一回合的事件喂给线上映射层，按 item id upsert 得到"落库后的 items"。
fn items_from_events(events: &[AgentEvent], turn_id: TurnId) -> Vec<Item> {
    let mut mapper = WireMapper::new(AgentScope::root(ThreadId::now(), RunId::now()), turn_id);
    let mut stored: Vec<Item> = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let seq = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        for frame in mapper.push(&AgentEventRecord::new(seq, event.clone())) {
            let Some(item) = persistable(&frame.notification) else {
                continue;
            };
            if let Some(existing) = stored.iter_mut().find(|stored| stored.id == item.id) {
                *existing = item;
            } else {
                stored.push(item);
            }
        }
    }
    stored
}

fn user_item(turn: TurnId, text: &str) -> Item {
    Item {
        seq: None,
        id: ItemId::now(),
        turn_id: turn,
        status: ItemStatus::Completed,
        kind: ItemKind::UserMessage {
            text: text.into(),
            images: Vec::new(),
        },
    }
}

// ------------------------------------------------------------------ 断言

/// `assistant.tool_calls` 后面必须紧跟应答**每一个**调用 id 的 tool 消息；
/// 孤立的 tool 消息同样非法（OpenAI 兼容接口会 400）。
fn assert_history_is_self_consistent(messages: &[Message]) {
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if message.role != Role::Assistant || message.tool_calls.is_empty() {
            assert_ne!(
                message.role,
                Role::Tool,
                "出现没有 assistant.tool_calls 的孤立 tool 消息: {messages:?}"
            );
            index += 1;
            continue;
        }
        let expected: Vec<&str> = message
            .tool_calls
            .iter()
            .map(|call| call.id.as_str())
            .collect();
        index += 1;
        let mut answered: Vec<String> = Vec::new();
        while index < messages.len() && messages[index].role == Role::Tool {
            answered.push(
                messages[index]
                    .tool_call_id
                    .clone()
                    .expect("tool 消息必须带 tool_call_id"),
            );
            index += 1;
        }
        for call_id in &expected {
            assert!(
                answered.iter().any(|answered| answered == call_id),
                "tool_call {call_id} 没有对应的 tool 消息；历史: {messages:?}"
            );
        }
        for answered_id in &answered {
            assert!(
                expected.contains(&answered_id.as_str()),
                "tool 消息 {answered_id} 没有对应的 assistant.tool_calls；历史: {messages:?}"
            );
        }
    }
}

fn scope() -> AgentScope {
    AgentScope::root(ThreadId::now(), RunId::now())
}

/// 跑一个回合，返回 `(终态, 事件, 本回合结束时的内存上下文)`。
async fn run_engine(
    engine: &Engine,
    messages: Vec<Message>,
) -> (EngineOutcome, Vec<AgentEvent>, Vec<Message>) {
    let sink = MemorySink::default();
    let mut ctx = TurnCtx::new(scope(), messages, &sink);
    let outcome = engine.run(&mut ctx).await.expect("回合有终态");
    (outcome, sink.events(), ctx.messages)
}

// ------------------------------------------------------- 1. 中断

/// 需要审批 → 回合**终态** `Interrupted`；审批行已落、没有执行工具、
/// 也没有产生 `ToolCall` item（所以历史里不会悬挂半个工具对）。
#[tokio::test]
async fn approval_interrupt_is_terminal_and_records_nothing_dangling() {
    let broker = Arc::new(RecordingBroker::default());
    let tool = Arc::new(CountingTool::default());
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        broker.clone(),
        ["write_file".to_owned()],
    )));
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "c1",
            "write_file",
        )])])),
        registry(tool.clone()),
        chain,
        4,
    );

    let (outcome, events, _messages) = run_engine(&engine, vec![Message::user("帮我改文件")]).await;
    let EngineOutcome::Interrupted {
        reason, payload, ..
    } = outcome
    else {
        panic!("需要审批应让回合以 Interrupted 收尾，得到 {outcome:?}");
    };
    assert_eq!(reason, "tool_approval");
    assert!(!tool.used.load(Ordering::SeqCst), "审批前工具绝不能执行");
    assert_eq!(payload["kind"], "tool_approval");
    assert_eq!(payload["tool_call_id"], "c1");
    assert_eq!(payload["action"], "write_file");
    assert_eq!(
        broker.opened().len(),
        1,
        "审批行必须先落成 pending（否则卡片答不了）"
    );
    assert_eq!(
        payload["approval_id"],
        broker.opened()[0].id.to_string(),
        "中断 payload 要能让卡片和审批行对上"
    );

    let turn = TurnId::now();
    let mut items = vec![user_item(turn, "帮我改文件")];
    items.extend(items_from_events(&events, turn));
    assert!(
        items
            .iter()
            .any(|item| matches!(&item.kind, ItemKind::ApprovalRequest { action, .. } if action == "write_file")),
        "审批卡片必须以 approval_request item 落库"
    );
    assert!(
        !items
            .iter()
            .any(|item| matches!(&item.kind, ItemKind::ToolCall { .. })),
        "中断发生在任何 ToolCallStarted 之前，不能留悬挂的 tool_call"
    );
    let projected = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&projected);
}

/// 中断不阻塞：`before_tool` 立刻返回（旧实现会等满 300s）。
#[tokio::test]
async fn approval_interrupt_returns_immediately() {
    let broker = Arc::new(RecordingBroker::default());
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        broker,
        ["write_file".to_owned()],
    )));
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "c1",
            "write_file",
        )])])),
        registry(Arc::new(CountingTool::default())),
        chain,
        4,
    );

    let started = Instant::now();
    let (outcome, _, _) = run_engine(&engine, vec![Message::user("改文件")]).await;
    let elapsed = started.elapsed();
    assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
    // 旧实现会等满 300s；这里只证明「不阻塞」。CI 共享 runner 上单次调度
    // 抖动能到 ~200ms，100ms 阈值会误报——留 1s 仍然离 300s 三个数量级。
    assert!(
        elapsed < Duration::from_secs(1),
        "中断必须立刻返回（不能等满 300s），实测 {elapsed:?}"
    );
}

/// 审批行落不下去 → 回合 `Stop`，并且**不发** `ApprovalRequested`
/// （宁可停回合，也不要留一张永远答不了的卡片）。
#[tokio::test]
async fn approval_store_failure_stops_instead_of_leaving_a_dead_card() {
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        Arc::new(RecordingBroker::failing("库挂了")),
        ["write_file".to_owned()],
    )));
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "c1",
            "write_file",
        )])])),
        registry(Arc::new(CountingTool::default())),
        chain,
        4,
    );

    let (outcome, events, _) = run_engine(&engine, vec![Message::user("改文件")]).await;
    let EngineOutcome::Stopped { reason, .. } = outcome else {
        panic!("落行失败应让回合 Stop，得到 {outcome:?}");
    };
    assert!(reason.contains("审批落库失败"), "原因要能定位：{reason}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
        "卡片先发出去就一定会悬空"
    );
}

// ------------------------------------------------------- 2. approve 续跑

/// approve 续跑：工具执行、落 `tool_result`、新回合继续并产出 agent 文本；
/// 历史里 `assistant(tool_calls)` + `tool` 成对。
#[tokio::test]
async fn approved_call_resumes_with_paired_history() {
    let broker = Arc::new(RecordingBroker::default());
    let tool = Arc::new(CountingTool::default());
    // 回合 1：中断。
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        broker.clone(),
        ["write_file".to_owned()],
    )));
    let first = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "c1",
            "write_file",
        )])])),
        registry(tool.clone()),
        chain,
        4,
    );
    let (outcome, events, _) = run_engine(&first, vec![Message::user("帮我改文件")]).await;
    assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
    let turn_one = TurnId::now();
    let mut items = vec![user_item(turn_one, "帮我改文件")];
    items.extend(items_from_events(&events, turn_one));

    // 回合 2：续跑（**同一条中间件链**——续跑不会再问一次审批）。
    let approval = broker.opened()[0].clone();
    let resume_call = ToolCall {
        id: approval.id.to_string(),
        name: approval.action.clone(),
        args: approval.payload.clone(),
    };
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        broker.clone(),
        ["write_file".to_owned()],
    )));
    let resumed = Engine::new(
        Arc::new(ScriptedModel::new(vec![text("改好了")])),
        registry(tool.clone()),
        chain,
        4,
    )
    .with_resume_calls(vec![ResumeCall::approve(resume_call)]);

    let history = HistoryProjection::project(&items, &ProjectionPolicy::default());
    let (outcome, events, messages) = run_engine(&resumed, history).await;
    let EngineOutcome::Completed { text: answer, .. } = outcome else {
        panic!("续跑应正常完成，得到 {outcome:?}");
    };
    assert_eq!(answer, "改好了");
    assert!(tool.used.load(Ordering::SeqCst), "批准后工具必须执行");
    assert_eq!(
        broker.opened().len(),
        1,
        "续跑不得再落一条审批（否则就是二次中断死循环）"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
        "续跑不得再发审批卡片"
    );

    // 落库：tool_call + tool_result 成对，且没有 user 消息被伪造。
    let turn_two = TurnId::now();
    items.extend(items_from_events(&events, turn_two));
    let projected = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&projected);
    assert_eq!(
        projected
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        1,
        "续跑不追加用户消息: {projected:?}"
    );
    let tool_message = projected
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("续跑必须落一条 tool 结果");
    assert_eq!(tool_message.content, "written");
    assert_eq!(
        tool_message.tool_call_id.as_deref(),
        Some(approval.id.to_string().as_str())
    );
    // 实时上下文与投影一致：一条 assistant 同时带正文与 tool_calls。
    let assistant = messages
        .iter()
        .find(|message| !message.tool_calls.is_empty())
        .expect("续跑要补一条 assistant(tool_calls)");
    assert_eq!(assistant.role, Role::Assistant);
    assert_eq!(assistant.tool_calls.len(), 1);
}

// ------------------------------------------------------- 3. deny 续跑

/// deny 续跑：不执行工具、结果是拒绝理由、模型基于拒绝继续回答。
#[tokio::test]
async fn denied_call_resumes_with_a_failure_result_and_no_execution() {
    let broker = Arc::new(RecordingBroker::default());
    let tool = Arc::new(CountingTool::default());
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        broker.clone(),
        ["write_file".to_owned()],
    )));
    let first = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "c1",
            "write_file",
        )])])),
        registry(tool.clone()),
        chain,
        4,
    );
    let (outcome, events, _) = run_engine(&first, vec![Message::user("帮我改文件")]).await;
    assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
    let turn_one = TurnId::now();
    let mut items = vec![user_item(turn_one, "帮我改文件")];
    items.extend(items_from_events(&events, turn_one));

    let approval = broker.opened()[0].clone();
    let reason = "用户拒绝执行 write_file：别动这个文件";
    let resume_call = ToolCall {
        id: approval.id.to_string(),
        name: approval.action.clone(),
        args: approval.payload.clone(),
    };
    let resumed = Engine::new(
        Arc::new(ScriptedModel::new(vec![text("那我不改了")])),
        registry(tool.clone()),
        MiddlewareChain::new(),
        4,
    )
    .with_resume_calls(vec![ResumeCall::deny(resume_call, reason)]);

    let history = HistoryProjection::project(&items, &ProjectionPolicy::default());
    let (outcome, events, messages) = run_engine(&resumed, history).await;
    let EngineOutcome::Completed { text: answer, .. } = outcome else {
        panic!("拒绝后续跑应正常完成，得到 {outcome:?}");
    };
    assert_eq!(answer, "那我不改了");
    assert!(!tool.used.load(Ordering::SeqCst), "被拒绝的工具绝不能执行");
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Tool
                && message.content == format!("ERROR: {reason}")),
        "模型必须看到拒绝理由: {messages:?}"
    );

    let turn_two = TurnId::now();
    items.extend(items_from_events(&events, turn_two));
    let result = items
        .iter()
        .find_map(|item| match &item.kind {
            ItemKind::ToolResult {
                call_id,
                ok,
                preview,
                ..
            } if call_id == &approval.id.to_string() => Some((*ok, preview.clone())),
            _ => None,
        })
        .expect("拒绝也要落一条 tool_result");
    assert!(!result.0);
    assert_eq!(result.1, reason);
    let projected = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&projected);
}

// ------------------------------------------------- 4. 工具不在当前工具面

/// 被 deny 规则移出工具面（或装配失败）时落**失败结果**，不是 500 / 不是崩溃。
#[tokio::test]
async fn resume_for_unknown_tool_lands_a_failure_result() {
    let approval_id = roostbot_agent::approval::ApprovalId::now();
    let resume = ResumeCall::approve(ToolCall {
        id: approval_id.to_string(),
        name: "ghost_tool".to_owned(),
        args: json!({}),
    });
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![text("工具没了，我换个办法")])),
        registry(Arc::new(CountingTool::default())),
        MiddlewareChain::new(),
        4,
    )
    .with_resume_calls(vec![resume]);

    let (outcome, events, messages) = run_engine(&engine, vec![Message::user("改文件")]).await;
    assert!(matches!(outcome, EngineOutcome::Completed { .. }));
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Tool
                && message.content.contains("不在本步工具面内")),
        "模型要看到失败原因: {messages:?}"
    );
    let items = items_from_events(&events, TurnId::now());
    let (ok, preview) = items
        .iter()
        .find_map(|item| match &item.kind {
            ItemKind::ToolResult { ok, preview, .. } => Some((*ok, preview.clone())),
            _ => None,
        })
        .expect("必须有失败结果");
    assert!(!ok);
    assert!(preview.contains("不在本步工具面内"), "{preview}");
}

// --------------------------------------------- 5. 续跑与投影同一条合并规则

/// 历史末尾是"只说了话、没调工具"的 assistant：续跑的调用**并入**那条消息，
/// 实时上下文与 `project()` 的同一条规则（否则两边的头会差一条，前缀缓存分叉）。
#[tokio::test]
async fn resume_merges_into_the_adjacent_assistant_message() {
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![text("改好了")])),
        registry(Arc::new(CountingTool::default())),
        MiddlewareChain::new(),
        4,
    )
    .with_resume_calls(vec![ResumeCall::approve(call("c1", "write_file"))]);

    let history = vec![
        Message::user("帮我改文件"),
        Message::assistant("我先看看这个文件", Vec::new()),
    ];
    let (outcome, _, messages) = run_engine(&engine, history).await;
    assert!(matches!(outcome, EngineOutcome::Completed { .. }));
    let assistant = &messages[1];
    assert_eq!(assistant.role, Role::Assistant);
    assert_eq!(assistant.content, "我先看看这个文件", "正文不能被吞");
    assert_eq!(assistant.tool_calls.len(), 1, "调用要并进同一条 assistant");
    assert_eq!(messages[2].role, Role::Tool);
    assert_history_is_self_consistent(&messages);
}

// --------------------------------------------- 6. 拒绝一切时不该有卡片

/// `DenyAllBroker`（没有审批者的宿主）：`open` 是 no-op，中断照旧成立，
/// 但不会产生审批行——这是"宁可拒绝也不要默默放行"的默认姿态。
#[tokio::test]
async fn deny_all_broker_still_interrupts_without_a_pending_row() {
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ApprovalGate::new(
        Arc::new(DenyAllBroker),
        ["write_file".to_owned()],
    )));
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "c1",
            "write_file",
        )])])),
        registry(Arc::new(CountingTool::default())),
        chain,
        4,
    );
    let (outcome, _, _) = run_engine(&engine, vec![Message::user("改文件")]).await;
    assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
}

// ------------------------------------------------- 7. park（issue #81）

/// 遇到 `wait_agent` 就 park 的中间件（与 `roostbot-api::run_waits::ParkGate`
/// 同一个位置：`before_tool`，在任何 `ToolCallStarted` 之前）。
#[derive(Debug)]
struct ParkOnWait;

#[async_trait]
impl Middleware for ParkOnWait {
    fn name(&self) -> &'static str {
        "park_on_wait"
    }

    async fn before_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        call: &ToolCall,
        _surface: &roostbot_agent::tool::ToolSurface,
    ) -> Flow {
        if call.name == "wait_agent" {
            Flow::Park {
                reason: "等待子代理 sa-00000001 结束".to_owned(),
                payload: json!({"child_run_id": "child-run"}),
            }
        } else {
            Flow::Continue
        }
    }
}

/// park：回合以 `Parked` 收尾，**不执行**工具、**不落** tool_call item
/// （否则下一回合投影会得到悬挂的工具调用，OpenAI 兼容接口直接 400）。
#[tokio::test]
async fn park_is_terminal_and_executes_nothing() {
    let tool = Arc::new(CountingTool::default());
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(ParkOnWait));
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![call(
            "wait-1",
            "wait_agent",
        )])])),
        registry(tool.clone()),
        chain,
        4,
    );

    let (outcome, events, _messages) = run_engine(&engine, vec![Message::user("等子代理")]).await;
    let EngineOutcome::Parked {
        reason, payload, ..
    } = outcome
    else {
        panic!("应 park，得到 {outcome:?}");
    };
    assert!(reason.contains("sa-00000001"), "{reason}");
    assert_eq!(payload["child_run_id"], "child-run");
    assert!(!tool.used.load(Ordering::SeqCst), "park 不能执行工具");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolCallStarted { .. })),
        "park 发生在派发之前，不能有 ToolCallStarted: {events:?}"
    );
    // 终态仍是 interrupted（协议不新增状态），但**不发** Interrupted 事件
    // （那会在前端渲染成一张没人能答的审批卡片）。
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Interrupted { .. })),
        "park 不是审批中断，不能落打断卡片"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::RunFinished {
            status: roostbot_agent::event::AgentStatus::Interrupted,
            ..
        }
    )));

    let turn = TurnId::now();
    let mut items = vec![user_item(turn, "等子代理")];
    items.extend(items_from_events(&events, turn));
    assert!(
        !items
            .iter()
            .any(|item| matches!(&item.kind, ItemKind::ToolCall { .. })),
        "park 前没有 ToolCallStarted，历史里不能有 tool_call"
    );
    let projected = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&projected);
}

/// park 的续跑：结果已经由唤醒方确定，**不执行** `wait_agent`；
/// 续跑回合物化 `tool_call + tool_result` 成对，模型看到注入的结论。
#[tokio::test]
async fn completed_resume_injects_the_result_without_executing_the_tool() {
    let tool = Arc::new(CountingTool::default());
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![text("收到子代理结论")])),
        registry(tool.clone()),
        MiddlewareChain::new(),
        4,
    )
    .with_resume_calls(vec![ResumeCall::completed(
        call("wait-1", "wait_agent"),
        CompletedCall::ok(
            json!({"message": "子代理找到了 3 处调用点", "timed_out": false}).to_string(),
            "子代理找到了 3 处调用点",
        ),
    )]);

    let history = vec![Message::user("等子代理")];
    let (outcome, events, messages) = run_engine(&engine, history).await;
    let EngineOutcome::Completed { text: answer, .. } = outcome else {
        panic!("续跑应正常完成，得到 {outcome:?}");
    };
    assert_eq!(answer, "收到子代理结论");
    assert!(
        !tool.used.load(Ordering::SeqCst),
        "completed 的结果是注入的，不得重新执行工具"
    );
    let tool_message = messages
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("续跑必须落一条 tool 结果");
    assert!(
        tool_message.content.contains("3 处调用点"),
        "{tool_message:?}"
    );

    let turn = TurnId::now();
    let mut items = items_from_events(&events, turn);
    let mut all = vec![user_item(turn, "等子代理")];
    all.append(&mut items);
    let projected = HistoryProjection::project(&all, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&projected);
    assert!(
        projected.iter().any(|message| message.role == Role::Tool
            && message.tool_call_id.as_deref() == Some("wait-1")),
        "注入的结果要挂在原 call_id 上: {projected:?}"
    );
}

//! 工具调用与结果的配对自洽（取消 / 中断后仍可重放）。
//!
//! 端到端口径（与线上同一条链路）：
//! 引擎事件 → [`WireMapper`]（线上 item，`roostbot-api` 落库用的同一张映射表）
//! → [`HistoryProjection::project`]（下一回合的模型上下文）。
//!
//! **最关键的一条**：取消一个正在 sleep 的工具后，下一回合投影出的消息序列里，
//! 每个 `assistant.tool_calls[*].id` 都必须能找到对应的 `role=tool` 消息。
//! 否则 OpenAI 兼容接口会回 400：
//! `An assistant message with 'tool_calls' must be followed by tool messages
//! responding to each tool_call_id`——用户点过一次"停止"就发不出下一句话。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::event::{AgentEvent, AgentEventRecord, AgentScope};
use roostbot_agent::middleware::{MiddlewareChain, TurnCtx};
use roostbot_agent::model::{ModelResponse, ScriptedModel, Usage};
use roostbot_agent::sink::{AgentSink, MemorySink};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_agent::{CancelFlag, Engine, EngineOutcome, Message, Role, ToolCall};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_protocol::notification::Notification;
use roostbot_store::thread::{HistoryProjection, ProjectionPolicy};
use roostbot_wire::WireMapper;
use serde_json::json;
use tokio::sync::Notify;

// ---------------------------------------------------------------- 工具与假模型

/// 固定输出、可并行的工具（正常路径 / 并行组用）。
#[derive(Debug)]
struct FixedTool {
    name: &'static str,
    content: &'static str,
}

#[async_trait]
impl Tool for FixedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<serde_json::Value>(self.name, "测试工具")
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(self.content))
    }
}

/// 会 sleep 的工具：取消 / 超时场景的受害者。
#[derive(Debug)]
struct SlowTool {
    name: &'static str,
    delay: Duration,
}

#[async_trait]
impl Tool for SlowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<serde_json::Value>(self.name, "慢工具")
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

fn tool_call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args: json!({}),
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

fn registry(tools: Vec<Arc<dyn Tool>>) -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool);
    }
    Arc::new(registry)
}

// ------------------------------------------------------------------ 事件 → item

/// 监听事件的 sink：记录全部事件，并在**指定调用的 `ToolCallStarted`** 发出时
/// 唤醒取消方。
///
/// 为什么不用"睡 50ms 再取消"：取消点必须确定地落在 `ToolCallStarted` 之后、
/// 工具结果之前。用事件本身当触发点，与机器快慢无关。
#[derive(Debug)]
struct WatchSink {
    events: Mutex<Vec<AgentEvent>>,
    notify_on_call: &'static str,
    notify: Arc<Notify>,
    fired: AtomicBool,
}

impl WatchSink {
    fn new(notify_on_call: &'static str) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            notify_on_call,
            notify: Arc::new(Notify::new()),
            fired: AtomicBool::new(false),
        }
    }

    fn events(&self) -> Vec<AgentEvent> {
        self.events.lock().expect("事件锁未被毒化").clone()
    }
}

impl AgentSink for WatchSink {
    fn emit(&self, record: AgentEventRecord) {
        let matched = matches!(
            &record.event,
            AgentEvent::ToolCallStarted { call_id, .. } if call_id == self.notify_on_call
        );
        if matched && !self.fired.swap(true, Ordering::SeqCst) {
            self.notify.notify_one();
        }
        self.events
            .lock()
            .expect("事件锁未被毒化")
            .push(record.event);
    }
}

async fn run_with<S: AgentSink>(engine: &Engine, prompt: &str, sink: &S) -> EngineOutcome {
    let mut ctx = TurnCtx::new(
        AgentScope::root(ThreadId::now(), RunId::now()),
        vec![Message::user(prompt)],
        sink,
    );
    engine
        .run(&mut ctx)
        .await
        .expect("取消 / 超时都是正常收尾，不应返回 Err")
}

/// 哪些通知携带"要落库的 item 快照"（与 `roostbot-api::conversation` 同口径）。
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

/// 把一回合的事件喂给线上映射层，按 item id upsert 得到落库后的 items。
///
/// upsert 是真实写路径的语义：`AgentMessage` 先 `ItemStarted`（空正文）再
/// `ItemCompleted`（全文），同一 id 后写覆盖前写。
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

// -------------------------------------------------------------------- item 构造

fn item(turn: TurnId, status: ItemStatus, kind: ItemKind) -> Item {
    Item {
        seq: None,
        id: ItemId::now(),
        turn_id: turn,
        status,
        kind,
    }
}

fn user_item(turn: TurnId, text: &str) -> Item {
    item(
        turn,
        ItemStatus::Completed,
        ItemKind::UserMessage {
            text: text.into(),
            images: Vec::new(),
        },
    )
}

fn assistant_item(turn: TurnId, text: &str) -> Item {
    item(
        turn,
        ItemStatus::Completed,
        ItemKind::AgentMessage { text: text.into() },
    )
}

/// 落库后的 `ToolCall` 只有 `ItemStarted`（`ToolCallFinished` 才发 completed），
/// 所以旧数据的悬挂调用是 `status = started` 的 item。
fn tool_call_item(turn: TurnId, call_id: &str) -> Item {
    item(
        turn,
        ItemStatus::Started,
        ItemKind::ToolCall {
            call_id: call_id.into(),
            name: "search".into(),
            args: json!({ "q": "x" }),
        },
    )
}

fn tool_result_item(turn: TurnId, call_id: &str, ok: bool, preview: &str) -> Item {
    item(
        turn,
        ItemStatus::Completed,
        ItemKind::ToolResult {
            call_id: call_id.into(),
            ok,
            preview: preview.into(),
            artifact: None,
        },
    )
}

// ---------------------------------------------------------------------- 断言

/// OpenAI 兼容接口的硬约束：`assistant.tool_calls` 后面必须紧跟应答**每一个**
/// 调用 id 的 tool 消息；反过来，孤立的 tool 消息同样非法。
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

fn assert_every_call_has_a_paired_result(messages: &[Message]) {
    assert_history_is_self_consistent(messages);
    for message in messages {
        for call in &message.tool_calls {
            assert!(
                messages.iter().any(|candidate| candidate.role == Role::Tool
                    && candidate.tool_call_id.as_deref() == Some(call.id.as_str())),
                "调用 {} 在下一回合上下文里没有结果；历史: {messages:?}",
                call.id
            );
        }
    }
}

fn tool_result_of<'a>(items: &'a [Item], call_id: &str) -> &'a Item {
    items
        .iter()
        .find(|item| {
            matches!(
                &item.kind,
                ItemKind::ToolResult { call_id: id, .. } if id == call_id
            )
        })
        .expect("items 里应有该调用的 ToolResult")
}

// ---------------------------------------------------------------- 1. 取消场景

/// 验收标准那条：取消一个正在 sleep 的工具 → 下一回合 `project()` 出来的序列
/// 里，每个 `assistant.tool_calls[*].id` 都能找到 `role=tool`。
#[tokio::test]
async fn cancel_while_tool_sleeps_still_projects_paired_history() {
    let flag = Arc::new(CancelFlag::new());
    let registry = registry(vec![Arc::new(SlowTool {
        name: "slow",
        delay: Duration::from_secs(5),
    })]);
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![tool_call(
            "c1", "slow",
        )])])),
        registry,
        MiddlewareChain::new(),
        4,
    )
    .with_cancellation(flag.clone());

    let sink = WatchSink::new("c1");
    let canceller = {
        let flag = flag.clone();
        let notify = Arc::clone(&sink.notify);
        tokio::spawn(async move {
            // 兜底超时：即使引擎没发出 started，也要让回合能结束（避免测试挂死）。
            drop(tokio::time::timeout(Duration::from_secs(10), notify.notified()).await);
            flag.cancel();
        })
    };
    let outcome = run_with(&engine, "查一下", &sink).await;
    canceller.await.expect("取消任务不应 panic");
    assert!(
        matches!(outcome, EngineOutcome::Stopped { .. }),
        "取消应返回 Stopped: {outcome:?}"
    );

    let events = sink.events();
    let started_at = events
        .iter()
        .position(
            |event| matches!(event, AgentEvent::ToolCallStarted { call_id, .. } if call_id == "c1"),
        )
        .expect("取消前应已发出 ToolCallStarted");
    let finished_at = events
        .iter()
        .position(|event| {
            matches!(event, AgentEvent::ToolCallFinished(outcome) if outcome.call_id == "c1")
        })
        .expect("取消也必须补一条 ToolCallFinished");
    let end_at = events
        .iter()
        .position(|event| matches!(event, AgentEvent::RunFinished { .. }))
        .expect("应恰好一个终态事件");
    assert!(
        started_at < finished_at && finished_at < end_at,
        "顺序必须是 ToolCallStarted → 合成的 ToolResult → 终态事件"
    );

    let turn = TurnId::now();
    let mut items = vec![user_item(turn, "查一下")];
    items.extend(items_from_events(&events, turn));
    // 下一回合：用户改口。
    items.push(user_item(TurnId::now(), "算了，换个思路"));

    let result = tool_result_of(&items, "c1");
    let ItemKind::ToolResult { ok, preview, .. } = &result.kind else {
        unreachable!("按 call_id 找出来的就是 ToolResult");
    };
    assert!(!ok, "取消的合成结果必须是 ok=false");
    assert!(
        preview.contains("已取消") && preview.contains("user"),
        "preview 要带取消原因: {preview}"
    );

    let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_every_call_has_a_paired_result(&messages);
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>(),
        [Role::User, Role::Assistant, Role::Tool, Role::User],
        "下一回合历史必须是 [user, assistant(tool_calls=[c1]), tool(c1), user]"
    );
    assert_eq!(messages[1].tool_calls[0].id, "c1");
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(messages[2].content, "ERROR: 已取消（user）");
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some("c1")),
        "投影里应有 c1 的 tool 消息；历史: {messages:?}"
    );
}

// ------------------------------------------------------------- 2. 旧数据兜底

/// 上线前写坏的历史（只有 `ToolCall`、没有 `ToolResult`）不能再毒下一轮：
/// 不产出悬挂调用、不产出空 assistant、不 panic。
#[test]
fn dangling_tool_call_from_old_data_is_skipped() {
    let turn = TurnId::now();
    let with_text = vec![
        user_item(turn, "查一下"),
        assistant_item(turn, "我来查"),
        tool_call_item(turn, "c1"),
        user_item(TurnId::now(), "算了，换个思路"),
    ];
    let messages = HistoryProjection::project(&with_text, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&messages);
    assert!(
        messages.iter().all(|message| message.tool_calls.is_empty()),
        "悬挂调用不能产出 tool_calls；历史: {messages:?}"
    );
    assert!(
        messages.iter().all(|message| message.role != Role::Tool),
        "没有结果的调用不该有 tool 消息"
    );
    assert!(
        messages
            .iter()
            .all(|message| !(message.role == Role::Assistant && message.content.is_empty())),
        "不能留下空 assistant；历史: {messages:?}"
    );
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>(),
        [Role::User, Role::Assistant, Role::User],
        "文本回答要保留，悬挂调用整条丢掉"
    );

    // 没有正文的悬挂调用：整条 assistant 都不该出现（只剩 user）。
    let bare = vec![
        user_item(turn, "查一下"),
        tool_call_item(turn, "c2"),
        user_item(TurnId::now(), "算了"),
    ];
    let messages = HistoryProjection::project(&bare, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&messages);
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>(),
        [Role::User, Role::User],
        "悬挂调用 + 无正文 → 不能合成空 assistant"
    );
}

// --------------------------------------------------------- 3. 正常路径不回归

/// 完成的工具仍产出 call + result 两条消息，顺序不变。
#[tokio::test]
async fn completed_tool_still_projects_call_then_result() {
    let registry = registry(vec![Arc::new(FixedTool {
        name: "search",
        content: "3 条",
    })]);
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![
            calls(vec![tool_call("c1", "search")]),
            text("查到了"),
        ])),
        registry,
        MiddlewareChain::new(),
        4,
    );
    let sink = MemorySink::default();
    let outcome = run_with(&engine, "查一下", &sink).await;
    assert!(
        matches!(outcome, EngineOutcome::Completed { .. }),
        "正常路径应完成: {outcome:?}"
    );

    let turn = TurnId::now();
    let mut items = vec![user_item(turn, "查一下")];
    items.extend(items_from_events(&sink.events(), turn));
    let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

    assert_eq!(
        messages.len(),
        4,
        "user + assistant(call) + tool + assistant"
    );
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>(),
        [Role::User, Role::Assistant, Role::Tool, Role::Assistant]
    );
    assert_eq!(messages[1].tool_calls.len(), 1);
    assert_eq!(messages[1].tool_calls[0].id, "c1");
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(messages[2].content, "3 条");
    assert_eq!(messages[3].content, "查到了");
    assert_history_is_self_consistent(&messages);
}

// ------------------------------------------------------- 4. 并行工具取消一个

/// 两个并行工具：先完成的那个保留真实结果，正在 sleep 的那个补"已取消"。
#[tokio::test]
async fn cancelling_one_parallel_tool_keeps_the_other_result() {
    let flag = Arc::new(CancelFlag::new());
    let registry = registry(vec![
        Arc::new(FixedTool {
            name: "fast",
            content: "done",
        }),
        Arc::new(SlowTool {
            name: "slow",
            delay: Duration::from_secs(5),
        }),
    ]);
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![calls(vec![
            tool_call("c1", "fast"),
            tool_call("c2", "slow"),
        ])])),
        registry,
        MiddlewareChain::new(),
        4,
    )
    .with_cancellation(flag.clone());

    // 取消点 = c2 的 `ToolCallStarted`：此时 c1 的真实结果已经按调用顺序发完。
    let sink = WatchSink::new("c2");
    let canceller = {
        let flag = flag.clone();
        let notify = Arc::clone(&sink.notify);
        tokio::spawn(async move {
            drop(tokio::time::timeout(Duration::from_secs(10), notify.notified()).await);
            flag.cancel();
        })
    };
    let outcome = run_with(&engine, "并行跑两个", &sink).await;
    canceller.await.expect("取消任务不应 panic");
    assert!(matches!(outcome, EngineOutcome::Stopped { .. }));

    let turn = TurnId::now();
    let mut items = vec![user_item(turn, "并行跑两个")];
    items.extend(items_from_events(&sink.events(), turn));

    let results: Vec<(&str, bool, &str)> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolResult {
                call_id,
                ok,
                preview,
                ..
            } => Some((call_id.as_str(), *ok, preview.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "两个调用各有一条结果: {results:?}");
    assert_eq!(results[0], ("c1", true, "done"), "先完成的结果必须保留");
    assert_eq!(results[1].0, "c2", "被取消的是第二个");
    assert!(!results[1].1);
    assert!(
        results[1].2.contains("已取消"),
        "只给被取消的那个补合成结果: {results:?}"
    );

    let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_every_call_has_a_paired_result(&messages);
}

// -------------------------------------------------------- 5. 窗口裁剪不切对

/// 窗口只能在 user 边界切；工具对要么整对留下、要么整对裁掉。
#[test]
fn window_trimming_never_splits_a_tool_pair() {
    let mut items = Vec::new();
    for index in 0..12 {
        let turn = TurnId::now();
        let call_id = format!("c{index}");
        items.push(user_item(turn, &format!("问{index}")));
        items.push(assistant_item(turn, &format!("答{index}")));
        items.push(tool_call_item(turn, &call_id));
        items.push(tool_result_item(turn, &call_id, true, "ok"));
    }
    let policy = ProjectionPolicy {
        max_turns: 3,
        max_messages: 1_000,
        sticky: false,
        sticky_block_turns: 25,
    };
    let messages = HistoryProjection::project(&items, &policy);

    assert_eq!(
        messages.len(),
        9,
        "最近 3 轮 × 3 条消息（call 并入 assistant）"
    );
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[0].content, "问9", "从第 9 轮开始，整轮保留");
    assert_every_call_has_a_paired_result(&messages);
}

// ----------------------------------------------------------- 6. 超时 preview

/// 工具超时（`ToolError::Timeout`）走**正常结果**路径：`ok=false`、preview 含"超时"。
#[tokio::test]
async fn tool_timeout_goes_through_the_normal_result_path() {
    let registry = registry(vec![Arc::new(SlowTool {
        name: "slow",
        delay: Duration::from_secs(5),
    })]);
    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![
            calls(vec![tool_call("c1", "slow")]),
            text("工具超时了，我换个办法"),
        ])),
        registry,
        MiddlewareChain::new(),
        4,
    )
    .with_tool_timeout(Duration::from_millis(10));

    let sink = MemorySink::default();
    let outcome = run_with(&engine, "查一下", &sink).await;
    assert!(
        matches!(outcome, EngineOutcome::Completed { .. }),
        "工具超时不是回合失败: {outcome:?}"
    );

    let events = sink.events();
    let finished = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolCallFinished(outcome) if outcome.call_id == "c1" => Some(outcome),
            _ => None,
        })
        .expect("超时也必须发 ToolCallFinished");
    assert!(!finished.ok);
    assert!(
        finished.preview.contains("超时"),
        "超时的 preview 要说清楚: {}",
        finished.preview
    );

    let turn = TurnId::now();
    let mut items = vec![user_item(turn, "查一下")];
    items.extend(items_from_events(&events, turn));
    let result = tool_result_of(&items, "c1");
    assert!(
        matches!(&result.kind, ItemKind::ToolResult { ok: false, preview, .. } if preview.contains("超时")),
        "落库的 ToolResult 也要带超时原因: {:?}",
        result.kind
    );

    let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
    assert_every_call_has_a_paired_result(&messages);
}

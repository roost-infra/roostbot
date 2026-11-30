//! T8/E：前缀不变量与"假模型缓存"验收。
//!
//! DeepSeek 的前缀缓存是**服务端自动**的：请求的前缀（从第一个 token 起逐字节）
//! 与上一次相同就命中，返回 `prompt_cache_hit_tokens`。这里用一个假模型模拟它：
//!
//! - 把一次请求摊平成"线上形状"的字节串（system / tools / 每条消息的
//!   role+content+reasoning+tool_calls+tool_call_id）；
//! - 按**与 `roostbot-compaction::estimate` 相同的启发式**切 token：
//!   每 4 个 ASCII 字符一个 token、每个非 ASCII 字符一个 token；
//! - `cache_read = 与上一次请求的最长公共 token 前缀长度`，
//!   `input = 本次请求的 token 数`（DeepSeek 的 `prompt_tokens` 含命中部分）。
//!
//! 近似方式写清楚：这是**字节/字符级**的粗略切分，不是厂商 tokenizer；只用于
//! 断言"不该变的前缀没变"，不能用于计费。
//!
//! 断言清单（任务书 E + 验收 1/2/3/5）：
//! 1. 回合内只追加：第 N 步 messages 的前 N-1 步逐字节相同；
//! 2. 跨回合：第二轮首请求的前缀 100% 命中第一轮最后一个请求；
//! 3. tools 跨步骤/跨回合相等（除显式变化）；
//! 4. 10 步回合的 `cache_read / input ≥ 0.95`；
//! 5. 中途注册工具 → 推迟到下一步生效 + 该步发 `RequestSeriesStarted`；
//! 6. 中途改系统消息（装技能）→ 只有那一步开新 series。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_agent::compression::{
    CompactionHeader, CompactionStrategy, CompressionReport, ContextCompression, NoCompression,
};
use roostbot_agent::engine::{Engine, EngineOutcome};
use roostbot_agent::event::{AgentEvent, AgentScope};
use roostbot_agent::message::{Message, ToolCall};
use roostbot_agent::middleware::{Flow, Middleware, MiddlewareChain, TurnCtx};
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_agent::sink::MemorySink;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::{RunId, ThreadId};
use serde_json::json;

// ---------------------------------------------------------------- 假模型

/// 脚本的一步：要么调工具，要么直接回文本。
#[derive(Debug, Clone)]
enum FakeStep {
    Tools(Vec<&'static str>),
    Text(&'static str),
}

/// 模拟服务端前缀缓存的假模型。
#[derive(Debug)]
struct FakeCacheModel {
    script: Mutex<VecDeque<FakeStep>>,
    /// 上一次请求的 token 序列（缓存命中只在相邻请求之间比较）。
    last_tokens: Mutex<Option<Vec<String>>>,
    requests: Mutex<Vec<ModelRequest>>,
    /// 每次请求的用量（与 `requests` 同序），测试直接读它。
    usages: Mutex<Vec<Usage>>,
}

impl FakeCacheModel {
    fn new(script: Vec<FakeStep>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            last_tokens: Mutex::new(None),
            requests: Mutex::new(Vec::new()),
            usages: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("锁未被毒化").clone()
    }

    fn usages(&self) -> Vec<Usage> {
        self.usages.lock().expect("锁未被毒化").clone()
    }
}

#[async_trait]
impl Model for FakeCacheModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.requests
            .lock()
            .expect("锁未被毒化")
            .push(request.clone());

        let tokens = tokenize(&wire_bytes(request));
        let cache_read_tokens = {
            let mut last = self.last_tokens.lock().expect("锁未被毒化");
            let cached = last
                .as_ref()
                .map_or(0, |previous| common_prefix_tokens(previous, &tokens));
            *last = Some(tokens.clone());
            u64::try_from(cached).unwrap_or(u64::MAX)
        };
        let usage = Usage {
            input_tokens: u64::try_from(tokens.len()).unwrap_or(u64::MAX),
            cache_read_tokens,
            output_tokens: 2,
            cache_write_tokens: 0,
            estimated: false,
            ..Usage::default()
        };
        // Usage 不是 Copy（issue #187 加了实际模型 key），记录与响应用两份。
        self.usages.lock().expect("锁未被毒化").push(usage.clone());

        let step = self
            .script
            .lock()
            .expect("锁未被毒化")
            .pop_front()
            .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))?;
        let mut response = ModelResponse {
            usage,
            ..ModelResponse::default()
        };
        match step {
            FakeStep::Text(text) => {
                response.text = Some(text.to_owned());
                response.finish_reason = Some("stop".to_owned());
            }
            FakeStep::Tools(names) => {
                response.tool_calls = names
                    .into_iter()
                    .enumerate()
                    .map(|(index, name)| ToolCall {
                        id: format!("call-{index}-{name}"),
                        name: name.to_owned(),
                        args: json!({}),
                    })
                    .collect();
                response.finish_reason = Some("tool_calls".to_owned());
            }
        }
        Ok(response)
    }
}

/// 一条消息的"线上形状"（provider 真正发出去的字段；不含内部 id / created_at）。
fn wire_message(message: &Message) -> String {
    let tool_calls: Vec<serde_json::Value> = message
        .tool_calls
        .iter()
        .map(|call| json!({ "id": call.id, "name": call.name, "args": call.args }))
        .collect();
    json!({
        "role": match message.role {
            roostbot_agent::Role::System => "system",
            roostbot_agent::Role::User => "user",
            roostbot_agent::Role::Assistant => "assistant",
            roostbot_agent::Role::Tool => "tool",
        },
        "content": message.content,
        "reasoning": message.reasoning,
        "tool_calls": tool_calls,
        "tool_call_id": message.tool_call_id,
    })
    .to_string()
}

/// 请求的线上字节串：system → tools → messages，顺序与 provider 的拼装一致。
fn wire_bytes(request: &ModelRequest) -> String {
    let mut out = String::new();
    if let Some(system) = &request.system {
        out.push_str("S|");
        out.push_str(system);
        out.push('\n');
    }
    out.push_str("T|");
    out.push_str(&serde_json::to_string(&request.tools).expect("tool specs 必须可序列化"));
    out.push('\n');
    for message in &request.messages {
        out.push_str("M|");
        out.push_str(&wire_message(message));
        out.push('\n');
    }
    out
}

/// 与 `roostbot-compaction::estimate` 同口径的粗略切分：4 ASCII / 1 非 ASCII。
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii = String::new();
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii.push(ch);
            if ascii.len() == 4 {
                tokens.push(std::mem::take(&mut ascii));
            }
        } else {
            if !ascii.is_empty() {
                tokens.push(std::mem::take(&mut ascii));
            }
            tokens.push(ch.to_string());
        }
    }
    if !ascii.is_empty() {
        tokens.push(ascii);
    }
    tokens
}

fn common_prefix_tokens(left: &[String], right: &[String]) -> usize {
    left.iter()
        .zip(right.iter())
        .take_while(|(a, b)| a == b)
        .count()
}

/// 请求消息在线上形状下逐字节相同（只比较 provider 会发的字段）。
fn same_wire_messages(previous: &[Message], current: &[Message]) -> bool {
    current.len() >= previous.len()
        && previous
            .iter()
            .zip(current.iter())
            .all(|(left, right)| wire_message(left) == wire_message(right))
}

// ---------------------------------------------------------------- 工具

#[derive(Debug)]
struct EchoTool {
    payload: String,
}

impl EchoTool {
    fn new(payload: impl Into<String>) -> Self {
        Self {
            payload: payload.into(),
        }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo".to_owned(),
            description: "echo the payload".to_owned(),
            parameters: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(self.payload.clone()))
    }
}

/// 只在 `late` 这个名字上存在的工具；[`InstallTool`] 会把它注册进 registry。
#[derive(Debug)]
struct LateTool;

#[async_trait]
impl Tool for LateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "late".to_owned(),
            description: "installed mid-turn".to_owned(),
            parameters: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("late ok"))
    }
}

/// 调一次就往 registry 里装一个新工具（模拟"回合中途装工具"）。
#[derive(Debug)]
struct InstallTool {
    registry: ToolRegistry,
}

#[async_trait]
impl Tool for InstallTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "install".to_owned(),
            description: "register the late tool".to_owned(),
            parameters: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        self.registry.register(Arc::new(LateTool));
        Ok(ToolOutput::text("installed"))
    }
}

/// 回合中途改系统消息（技能清单变化走的就是这条路：`SkillPrompt` 的文本变了）。
#[derive(Debug)]
struct SkillListChange {
    step: u32,
}

#[async_trait]
impl Middleware for SkillListChange {
    fn name(&self) -> &'static str {
        "test_skill_list_change"
    }

    async fn before_model(&self, ctx: &mut TurnCtx<'_>, request: &mut ModelRequest) -> Flow {
        if ctx.step == self.step {
            // 引擎的 system 字段恒为 None；技能清单是消息列表里的前导 system 消息。
            // 装技能会**持久**改掉这条消息（写回 ctx），所以下一步不应该再判成"变了"。
            let text = "可用技能（Skills）\n- late: 刚装的技能\n";
            if let Some(message) = ctx.messages.first_mut()
                && message.role == roostbot_agent::Role::System
            {
                text.clone_into(&mut message.content);
            }
            if let Some(message) = request.messages.first_mut()
                && message.role == roostbot_agent::Role::System
            {
                text.clone_into(&mut message.content);
            }
        }
        Flow::Continue
    }
}

// ---------------------------------------------------------------- 压缩钩子

/// 数次数、只在需要时砍掉最旧一条消息的假压缩器。
#[derive(Debug)]
struct CountingCompression {
    calls: AtomicUsize,
    overflow: bool,
}

impl CountingCompression {
    fn new(overflow: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            overflow,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ContextCompression for CountingCompression {
    fn needs_overflow_compaction(&self, _messages: &[Message]) -> bool {
        self.overflow
    }

    async fn compress(
        &self,
        messages: &mut Vec<Message>,
        _header: &CompactionHeader,
    ) -> Option<CompressionReport> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if messages.len() < 2 {
            return None;
        }
        let before = u32::try_from(messages.len()).unwrap_or(u32::MAX);
        messages.remove(0);
        Some(CompressionReport {
            strategy: CompactionStrategy::Budget,
            tokens_before: before,
            tokens_after: before.saturating_sub(1),
            dropped_turns: 1,
            summary: None,
            usage: None,
        })
    }
}

// ---------------------------------------------------------------- 脚手架

fn scope() -> AgentScope {
    AgentScope::root(ThreadId::now(), RunId::now())
}

fn registry_with(tools: Vec<Arc<dyn Tool>>) -> ToolRegistry {
    let registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool);
    }
    registry
}

fn series_events(events: &[AgentEvent]) -> Vec<(u64, String, u32)> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::RequestSeriesStarted {
                series_id,
                reason,
                step,
            } => Some((*series_id, reason.clone(), *step)),
            _ => None,
        })
        .collect()
}

async fn run_turn(
    registry: &ToolRegistry,
    chain: MiddlewareChain,
    model: Arc<dyn Model>,
    messages: Vec<Message>,
    sink: &MemorySink,
) -> EngineOutcome {
    let engine = Engine::new(model, Arc::new(registry.clone()), chain, 16);
    let mut ctx = TurnCtx::new(scope(), messages, sink);
    engine.run(&mut ctx).await.expect("回合应成功")
}

// ---------------------------------------------------------------- 1) 10 步回合

#[tokio::test]
async fn ten_step_turn_hits_at_least_95_percent() {
    // 真实形状：10 步回合的前缀**不是冷的**——上一轮对话的历史已经在服务端
    // 前缀缓存里。冷启动的 10 步回合理论上限是 `1 - 2/(n+1) ≈ 0.82`
    // （每一步的请求都比上一步长，最后一次请求从未被复用），所以验收里的
    // 0.95 只对"带着已缓存历史前缀的长回合"成立。这里先跑一轮把历史焐热，
    // 再跑 10 步，命中率按**第二个回合**的累计用量算。
    let registry = registry_with(vec![Arc::new(EchoTool::new("x".repeat(400)))]);
    let mut script = vec![FakeStep::Text("历史已就绪")];
    script.extend((0..9).map(|_| FakeStep::Tools(vec!["echo"])));
    script.push(FakeStep::Text("done"));
    let model = Arc::new(FakeCacheModel::new(script));

    // 第一轮：一大段历史，把前缀塞进服务端缓存。
    let warm_sink = MemorySink::default();
    let warm = {
        let engine = Engine::new(
            model.clone(),
            Arc::new(registry.clone()),
            MiddlewareChain::new(),
            8,
        );
        let mut ctx = TurnCtx::new(
            scope(),
            vec![Message::user("abcd".repeat(5_000))],
            &warm_sink,
        );
        engine.run(&mut ctx).await.expect("预热回合应成功");
        ctx.messages
    };

    // 第二轮：10 步回合（历史 + 新任务）。
    let mut messages = warm;
    messages.push(Message::user("请完成一个十步任务。"));
    let sink = MemorySink::default();
    let outcome = {
        let engine = Engine::new(
            model.clone(),
            Arc::new(registry.clone()),
            MiddlewareChain::new(),
            16,
        );
        let mut ctx = TurnCtx::new(scope(), messages, &sink);
        engine.run(&mut ctx).await.expect("回合应成功")
    };

    let requests = model.requests();
    // 第 0 条是预热回合；第 1..=10 条是 10 步回合。
    assert_eq!(requests.len(), 11, "预热 1 次 + 10 步回合 10 次");
    let turn_requests = &requests[1..];
    assert_eq!(turn_requests.len(), 10);

    // 断言 1：回合内只追加（前 N 步的消息逐字节相同）。
    for window in turn_requests.windows(2) {
        assert!(
            same_wire_messages(&window[0].messages, &window[1].messages),
            "第 N 步必须在上一步消息之后只追加"
        );
    }

    // 断言 3：tools 跨步骤完全相等。
    let first_tools = serde_json::to_string(&turn_requests[0].tools).expect("可序列化");
    for request in turn_requests {
        assert_eq!(
            serde_json::to_string(&request.tools).expect("可序列化"),
            first_tools,
            "工具表在回合内不能抖动"
        );
    }

    // 验收 1：cache_read / input ≥ 0.95。
    let usage = outcome.usage().clone();
    let ratio = usage.cache_hit_ratio().expect("input > 0");
    assert!(
        ratio >= 0.95,
        "10 步回合命中率必须 ≥ 0.95，实际 {ratio:.4}（input={} cache={}）",
        usage.input_tokens,
        usage.cache_read_tokens
    );
    // 没有改写时不会出现任何 series 打断（初始序列 1 不发 marker）。
    assert_eq!(
        series_events(&sink.events()),
        Vec::<(u64, String, u32)>::new(),
        "只追加的回合不该出现 series 打断"
    );
}

// ---------------------------------------------------------------- 2) 两轮对话

#[tokio::test]
async fn second_turn_first_request_reuses_first_turn_last_request() {
    let registry = registry_with(vec![Arc::new(EchoTool::new("y".repeat(200)))]);
    let model = Arc::new(FakeCacheModel::new(vec![
        // 第一轮
        FakeStep::Tools(vec!["echo"]),
        FakeStep::Text("第一轮结束"),
        // 第二轮
        FakeStep::Text("第二轮结束"),
    ]));

    let sink = MemorySink::default();
    let first = {
        let engine = Engine::new(
            model.clone(),
            Arc::new(registry.clone()),
            MiddlewareChain::new(),
            8,
        );
        let mut ctx = TurnCtx::new(scope(), vec![Message::user("第一轮问题".repeat(8))], &sink);
        engine.run(&mut ctx).await.expect("第一轮应成功");
        ctx.messages
    };
    let last_first_turn = model.requests().pop().expect("第一轮至少一次请求");
    let last_tokens = tokenize(&wire_bytes(&last_first_turn));

    // 第二轮 = 第一轮的完整历史 + 新 user 消息（与 `spawn_run` 的装配顺序一致）。
    let mut second_messages = first;
    second_messages.push(Message::user("第二轮问题"));
    let second = {
        let engine = Engine::new(
            model.clone(),
            Arc::new(registry.clone()),
            MiddlewareChain::new(),
            8,
        );
        let mut ctx = TurnCtx::new(scope(), second_messages, &sink);
        engine.run(&mut ctx).await.expect("第二轮应成功");
        ctx.messages.last().cloned().expect("第二轮有终态消息")
    };
    assert_eq!(second.content, "第二轮结束");

    let requests = model.requests();
    let second_first = &requests[2];
    // 断言 2：第二轮首请求的前缀 100% 覆盖第一轮最后一个请求。
    let tokens = tokenize(&wire_bytes(second_first));
    assert_eq!(
        common_prefix_tokens(&last_tokens, &tokens),
        last_tokens.len(),
        "第二轮首请求必须逐 token 命中第一轮最后一个请求的全部内容"
    );
    assert_eq!(
        model.usages()[2].cache_read_tokens,
        u64::try_from(last_tokens.len()).unwrap(),
        "假模型算出的 cache_read_tokens 应等于第一轮最后请求的全部 token"
    );
    // 断言 3：tools 跨回合相等。
    assert_eq!(
        serde_json::to_string(&requests[0].tools).expect("可序列化"),
        serde_json::to_string(&second_first.tools).expect("可序列化"),
        "跨回合工具表必须逐字节相同"
    );
    // 消息也是只追加（第一轮最后请求是第二轮首请求的消息前缀）。
    assert!(same_wire_messages(
        &last_first_turn.messages,
        &second_first.messages
    ));
}

// ---------------------------------------------------------------- 5) 中途注册工具

#[tokio::test]
async fn tool_added_mid_turn_appears_next_step_and_switches_series() {
    // 初始表里**没有** late；install 调一次才会把它注册进去。
    let registry = ToolRegistry::new();
    registry.register(Arc::new(InstallTool {
        registry: registry.clone(),
    }));

    let model = Arc::new(FakeCacheModel::new(vec![
        FakeStep::Tools(vec!["install"]),
        FakeStep::Tools(vec!["late"]),
        FakeStep::Text("done"),
    ]));
    let sink = MemorySink::default();
    run_turn(
        &registry,
        MiddlewareChain::new(),
        model.clone(),
        vec![Message::user("装一个工具再用它")],
        &sink,
    )
    .await;

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        tool_names(&requests[0]),
        ["install"],
        "步内注册的新工具本步不广告"
    );
    assert_eq!(
        tool_names(&requests[1]),
        ["install", "late"],
        "安装动作必须推迟到下一步的工具面快照"
    );
    assert_eq!(tool_names(&requests[2]), ["install", "late"]);

    let markers = series_events(&sink.events());
    assert_eq!(
        markers,
        vec![(2, "tools_changed".to_owned(), 1)],
        "工具表变化只在下一步开新 series（且只开一次）"
    );
}

fn tool_names(request: &ModelRequest) -> Vec<&str> {
    request
        .tools
        .iter()
        .map(|spec| spec.name.as_str())
        .collect()
}

// ---------------------------------------------------------------- 3) 中途改技能清单

#[tokio::test]
async fn skill_list_change_switches_series_only_at_that_step() {
    let registry = registry_with(vec![Arc::new(EchoTool::new("ok"))]);
    let model = Arc::new(FakeCacheModel::new(vec![
        FakeStep::Tools(vec!["echo"]),
        FakeStep::Tools(vec!["echo"]),
        FakeStep::Text("done"),
    ]));
    let mut chain = MiddlewareChain::new();
    chain.push(Arc::new(SkillListChange { step: 1 }));

    let sink = MemorySink::default();
    let messages = vec![
        Message::system("可用技能（Skills）\n- base: 老技能\n"),
        Message::user("先做一步，再装技能"),
    ];
    run_turn(&registry, chain, model.clone(), messages, &sink).await;

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    // 第 0 步用旧清单；第 1 步起用新清单（技能清单是消息里的前导 system）。
    assert!(requests[0].messages[0].content.contains("- base: 老技能"));
    assert!(
        requests[1].messages[0]
            .content
            .contains("- late: 刚装的技能")
    );
    // "只追加"在第 1 步不成立——这正是 series 要标记的改写。
    assert!(!same_wire_messages(
        &requests[0].messages,
        &requests[1].messages
    ));

    assert_eq!(
        series_events(&sink.events()),
        vec![(2, "system_changed".to_owned(), 1)],
        "技能清单变化只在发生的那一步开新 series"
    );
}

// ---------------------------------------------------------------- C) 回合边界压缩

#[tokio::test]
async fn compression_runs_at_turn_boundary_only_by_default() {
    let registry = registry_with(vec![Arc::new(EchoTool::new("ok"))]);
    let model = Arc::new(FakeCacheModel::new(vec![
        FakeStep::Tools(vec!["echo"]),
        FakeStep::Text("done"),
    ]));
    let compression = Arc::new(CountingCompression::new(false));

    let engine = Engine::new(model.clone(), Arc::new(registry), MiddlewareChain::new(), 8)
        .with_compression(compression.clone());
    let sink = MemorySink::default();
    let mut ctx = TurnCtx::new(
        scope(),
        vec![
            Message::user("旧问题一"),
            Message::user("旧问题二"),
            Message::user("新问题"),
        ],
        &sink,
    );
    engine.run(&mut ctx).await.expect("回合应成功");

    assert_eq!(
        compression.calls(),
        1,
        "默认只在回合边界压一次，回合内不再压"
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        same_wire_messages(&requests[0].messages, &requests[1].messages),
        "回合边界压缩后，回合内仍然只追加"
    );
    assert_eq!(
        series_events(&sink.events()),
        Vec::<(u64, String, u32)>::new()
    );
}

#[tokio::test]
async fn overflow_compression_mid_turn_switches_series_with_reason() {
    let registry = registry_with(vec![Arc::new(EchoTool::new("ok"))]);
    let model = Arc::new(FakeCacheModel::new(vec![
        FakeStep::Tools(vec!["echo"]),
        FakeStep::Text("done"),
    ]));
    let compression = Arc::new(CountingCompression::new(true));

    let engine = Engine::new(model.clone(), Arc::new(registry), MiddlewareChain::new(), 8)
        .with_compression(compression.clone());
    let sink = MemorySink::default();
    let mut ctx = TurnCtx::new(
        scope(),
        vec![
            Message::user("旧问题一"),
            Message::user("旧问题二"),
            Message::user("新问题"),
        ],
        &sink,
    );
    engine.run(&mut ctx).await.expect("回合应成功");

    assert_eq!(
        compression.calls(),
        2,
        "第一步（边界）+ 第二步（超窗例外）各压一次"
    );
    assert_eq!(
        series_events(&sink.events()),
        vec![(2, "compression".to_owned(), 1)],
        "中途压缩必须显式开新 series 并标 reason=compression"
    );
}

// ---------------------------------------------------------------- 默认实现

#[test]
fn no_compression_never_triggers_mid_turn() {
    // 默认实现是 `false`：没有预算信息的压缩钩子永远不会触发中途压缩。
    let messages = [Message::user("x")];
    assert!(!NoCompression.needs_overflow_compaction(&messages));
}

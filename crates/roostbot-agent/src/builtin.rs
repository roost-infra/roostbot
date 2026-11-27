//! 内置中间件：开箱即用的三个。
//!
//! 刻意保持"小"：复杂的（压缩、运行时上下文、工具面冻结）属于产品层，
//! 等真实需求出现再写，而不是现在猜。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use crate::approval::{ApprovalBroker, ApprovalId, ApprovalRequest};
use crate::event::AgentEvent;
use crate::message::{Message, ToolCall};
use crate::middleware::{Flow, Middleware, TurnCtx};
use crate::model::ModelResponse;

/// 把系统提示词放到消息列表最前面（只放一次）。
#[derive(Debug, Clone)]
pub struct SystemPrompt {
    text: String,
}

impl SystemPrompt {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

#[async_trait]
impl Middleware for SystemPrompt {
    fn name(&self) -> &'static str {
        "system_prompt"
    }

    async fn before_turn(&self, ctx: &mut TurnCtx<'_>) -> Flow {
        let has_system = ctx
            .messages
            .first()
            .is_some_and(|msg| msg.role == crate::message::Role::System);
        if !has_system {
            ctx.messages.insert(0, Message::system(self.text.clone()));
        }
        Flow::Continue
    }
}

/// 需要人工确认的工具。
///
/// 命中 `guarded` 前缀**或**工具自己在工具面上声明了审批要求
/// （`Tool::requires_approval`，插件按清单里的高危权限声明）时，
/// **不再阻塞等人**：把审批落成待决行 + `ApprovalRequested` item，然后返回
/// `Flow::Interrupt`，让回合**立刻**以 `Interrupted` 收尾（终态）。
///
/// 为什么不是"等 300 秒"（契约 `approvals.md` §5）：阻塞等待会把 run 槽位、
/// 准入与一个 SSE 订阅一起占死；用户点停止要等满超时才生效；前端不接作答时
/// 工具永远不执行。改成终态中断后，回合不占任何槽，作答接口负责**续跑**。
///
/// 放行规则的判定顺序：
/// 1. broker 的线程级规则 `is_preapproved` 命中 → 不问、也不发 item；
/// 2. 否则 `broker.open` 落 pending → 发 `ApprovalRequested` → 中断。
///
/// 批量：同一次 assistant 响应里可能有多个需要审批的调用。本中间件在**第一个**
/// 命中处就把本步**所有**需要审批的调用一起落成 pending、一起发 item，并放进
/// 同一个中断的 `payload.action_requests` 列表。作答仍然逐个推进（每个
/// `/answer` 结算一条、续跑一次），但不会出现"批准了第一个，第二个消失"。
#[derive(Debug)]
pub struct ApprovalGate {
    broker: Arc<dyn ApprovalBroker>,
    guarded: Vec<String>,
    /// 请求里携带的超时（秒），决定审批行的 `expires_at`。
    timeout_secs: u64,
}

impl ApprovalGate {
    #[must_use]
    pub fn new(broker: Arc<dyn ApprovalBroker>, guarded: impl IntoIterator<Item = String>) -> Self {
        Self {
            broker,
            guarded: guarded.into_iter().collect(),
            timeout_secs: 300,
        }
    }

    /// 显式设置请求超时（`ROOSTBOT_APPROVAL_TIMEOUT_SECS`，默认 300）。
    #[must_use]
    pub const fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// 命中守卫前缀（配置侧的"哪些内置工具要问"）。
    fn matches_guarded(&self, tool: &str) -> bool {
        self.guarded
            .iter()
            .any(|prefix| tool.starts_with(prefix.as_str()))
    }

    /// 是否要问用户：**工具面声明**（插件高危权限）或守卫前缀，二者取或。
    fn needs_approval(&self, tool: &str, surface: &crate::tool::ToolSurface) -> bool {
        surface.requires_approval(tool) || self.matches_guarded(tool)
    }
}

/// 中断原因：审批插话的稳定取值（前端按它分支，契约 §7）。
pub const TOOL_APPROVAL_REASON: &str = "tool_approval";

#[async_trait]
impl Middleware for ApprovalGate {
    fn name(&self) -> &'static str {
        "approval_gate"
    }

    async fn before_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call: &ToolCall,
        surface: &crate::tool::ToolSurface,
    ) -> Flow {
        if !self.needs_approval(&call.name, surface) {
            return Flow::Continue;
        }
        // 持久化规则命中：直接放行，**不产生**一条"问了又立刻通过"的 item。
        if self.broker.is_preapproved(&call.name).await {
            return Flow::Continue;
        }

        // 本步所有需要审批的调用（含自己），按模型给出的顺序。
        // `step_tool_calls` 是引擎在每个派发循环开始前写入的**同一份**视图；
        // 之前已经执行过的调用不在其中（它们要么不需要审批，要么已被规则放行）。
        let step_calls = ctx.step_tool_calls().to_vec();
        let mut candidates: Vec<ToolCall> = Vec::new();
        for candidate in &step_calls {
            if !self.needs_approval(&candidate.name, surface) {
                continue;
            }
            if self.broker.is_preapproved(&candidate.name).await {
                continue;
            }
            candidates.push(candidate.clone());
        }
        if candidates.is_empty() {
            // 理论上不可达（当前调用必然入选）；保守地只问自己。
            candidates.push(call.clone());
        }

        let mut requests = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let request = ApprovalRequest {
                id: ApprovalId::now(),
                action: candidate.name.clone(),
                reason: format!("工具 {} 需要确认", candidate.name),
                payload: candidate.args.clone(),
                timeout_secs: self.timeout_secs,
            };
            // 先落行、再发 item：前端看到卡片时，`POST /answer` 一定能查到它。
            if let Err(err) = self.broker.open(&request).await {
                return Flow::Stop {
                    reason: format!("审批落库失败（{}）：{err}", candidate.name),
                };
            }
            ctx.emit(AgentEvent::ApprovalRequested {
                approval_id: request.id,
                action: request.action.clone(),
                payload: request.payload.clone(),
            });
            requests.push(RequestEntry {
                approval_id: request.id,
                call_id: candidate.id.clone(),
                action: request.action,
                args: request.payload,
                description: request.reason,
            });
        }

        // 中断 payload：既能只读"第一个"（旧前端），也能按列表渲染批量卡片。
        let first = &requests[0];
        Flow::Interrupt {
            reason: TOOL_APPROVAL_REASON.to_owned(),
            payload: serde_json::json!({
                "kind": TOOL_APPROVAL_REASON,
                "approval_id": first.approval_id.to_string(),
                "action": first.action,
                "payload": first.args,
                "call_id": first.call_id,
                "action_requests": requests
                    .iter()
                    .map(RequestEntry::to_json)
                    .collect::<Vec<_>>(),
            }),
        }
    }
}

/// 一条待决审批在中断 payload 里的形状（`action_requests[*]`）。
///
/// 字段名对齐任务契约：`action` / `args` / `description`；
/// `approval_id` 就是作答时的 `{approval_id}`，`call_id` 是模型那次 tool_call 的 id
/// （前端可以用它把卡片和这次调用对上）。
#[derive(Debug, Clone)]
struct RequestEntry {
    approval_id: ApprovalId,
    call_id: String,
    action: String,
    args: serde_json::Value,
    description: String,
}

impl RequestEntry {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "approval_id": self.approval_id.to_string(),
            "call_id": self.call_id,
            "action": self.action,
            "args": self.args,
            "description": self.description,
        })
    }
}

/// 用量预算：超过上限就收尾。
#[derive(Debug)]
pub struct UsageBudget {
    max_tokens: u64,
    used: AtomicU64,
}

impl UsageBudget {
    #[must_use]
    pub fn new(max_tokens: u64) -> Self {
        Self {
            max_tokens,
            used: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Middleware for UsageBudget {
    fn name(&self) -> &'static str {
        "usage_budget"
    }

    async fn after_model(&self, _ctx: &mut TurnCtx<'_>, response: &mut ModelResponse) -> Flow {
        let spent = response
            .usage
            .input_tokens
            .saturating_add(response.usage.output_tokens);
        let total = self.used.fetch_add(spent, Ordering::SeqCst) + spent;
        if total > self.max_tokens {
            Flow::Stop {
                reason: format!("token 预算超限：{total} > {}", self.max_tokens),
            }
        } else {
            Flow::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;
    use crate::approval::{ApprovalBroker, ApprovalDecision, ApprovalError, DenyAllBroker};
    use crate::engine::{Engine, EngineOutcome};
    use crate::event::{AgentScope, AgentStatus};
    use crate::middleware::MiddlewareChain;
    use crate::model::{ModelResponse, ScriptedModel, Usage};
    use crate::sink::MemorySink;
    use crate::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};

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

    /// 一条工具调用响应。
    fn tool_call_response(name: &str) -> ModelResponse {
        ModelResponse {
            tool_calls: vec![ToolCall {
                id: "c1".to_owned(),
                name: name.to_owned(),
                args: json!({"path": "a.txt"}),
            }],
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    fn two_calls() -> ModelResponse {
        ModelResponse {
            tool_calls: vec![
                ToolCall {
                    id: "c1".to_owned(),
                    name: "write_file".to_owned(),
                    args: json!({"path": "a.txt"}),
                },
                ToolCall {
                    id: "c2".to_owned(),
                    name: "write_file".to_owned(),
                    args: json!({"path": "b.txt"}),
                },
            ],
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    fn ctx(sink: &MemorySink) -> TurnCtx<'_> {
        TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("改一下这个文件")],
            sink,
        )
    }

    fn registry_with(tool: Arc<dyn Tool>) -> Arc<ToolRegistry> {
        let registry = ToolRegistry::new();
        registry.register(tool);
        Arc::new(registry)
    }

    /// 记录 `open` 的 broker：**阻塞等待**一律 panic——终态中断路径不许问两次。
    #[derive(Debug, Default)]
    struct RecordingBroker {
        opened: Mutex<Vec<ApprovalRequest>>,
        preapproved: Vec<String>,
    }

    impl RecordingBroker {
        fn opened(&self) -> Vec<ApprovalRequest> {
            self.opened.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl ApprovalBroker for RecordingBroker {
        async fn request(
            &self,
            _request: ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            panic!("终态中断路径不得阻塞等待作答");
        }

        async fn open(&self, request: &ApprovalRequest) -> Result<(), ApprovalError> {
            self.opened
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            Ok(())
        }

        async fn is_preapproved(&self, action: &str) -> bool {
            self.preapproved.iter().any(|name| name == action)
        }
    }

    /// 1) guarded 工具 → 回合**终态** `Interrupted`（不是 Stop），工具没执行，
    ///    审批行已落（`open` 被调用），且 `ApprovalRequested` 在中断事件**之前**。
    #[tokio::test]
    async fn guarded_tool_interrupts_the_turn() {
        let tool = Arc::new(CountingTool::default());
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            broker.clone(),
            ["write_file".to_owned()],
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![tool_call_response("write_file")])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("中断不是引擎错误");
        let EngineOutcome::Interrupted {
            reason, payload, ..
        } = outcome
        else {
            panic!("需要审批应让回合以 Interrupted 收尾，得到 {outcome:?}");
        };
        assert_eq!(reason, TOOL_APPROVAL_REASON);
        assert!(!tool.used.load(Ordering::SeqCst), "审批前工具绝不能执行");

        // 审批行已落成 pending（不阻塞）。
        let opened = broker.opened();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].action, "write_file");
        assert_eq!(payload["approval_id"], opened[0].id.to_string());
        assert_eq!(payload["call_id"], "c1");
        assert_eq!(payload["action"], "write_file");
        assert_eq!(payload["kind"], "tool_approval");

        let events = sink.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "中断前必须先把审批 item 发出去（前端先看到卡片）"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalResolved { .. })),
            "中断路径不结算审批：结算在 /answer + 续跑回合里"
        );
        let requested_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ApprovalRequested { .. }))
            .expect("有 ApprovalRequested");
        let interrupted_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::Interrupted { .. }))
            .expect("有 Interrupted");
        assert!(
            requested_at < interrupted_at,
            "时序：ApprovalRequested 必须在 Interrupted 之前"
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Interrupted,
                ..
            })
        ));
        // 中断没有执行任何工具：items 里不会出现 ToolCall，也就不会悬挂。
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCallStarted { .. } | AgentEvent::ToolCallFinished(_)
        )));
    }

    /// 2) 批量：同一次响应里两个需要审批的调用 → **一个**中断、两条审批行、
    ///    两条 `ApprovalRequested`，`action_requests` 里两条都在。
    #[tokio::test]
    async fn batch_of_guarded_calls_goes_into_one_interrupt() {
        let tool = Arc::new(CountingTool::default());
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            broker.clone(),
            ["write_file".to_owned()],
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![two_calls()])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("中断不是引擎错误");
        let EngineOutcome::Interrupted { payload, .. } = outcome else {
            panic!("需要审批应让回合以 Interrupted 收尾，得到 {outcome:?}");
        };
        assert_eq!(broker.opened().len(), 2, "两个调用各落一条 pending");
        let requests = payload["action_requests"]
            .as_array()
            .expect("action_requests 是列表");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["call_id"], "c1");
        assert_eq!(requests[1]["call_id"], "c2");
        assert_eq!(requests[0]["args"]["path"], "a.txt");
        assert_eq!(requests[1]["args"]["path"], "b.txt");
        // 卡片按审批 id 作答，所以两条的审批 id 必须是它们自己的行。
        let opened = broker.opened();
        assert_eq!(requests[0]["approval_id"], opened[0].id.to_string());
        assert_eq!(requests[1]["approval_id"], opened[1].id.to_string());
        let requested = sink
            .events()
            .iter()
            .filter(|event| matches!(event, AgentEvent::ApprovalRequested { .. }))
            .count();
        assert_eq!(requested, 2, "每条审批都要有自己的卡片");
        assert!(!tool.used.load(Ordering::SeqCst));
    }

    /// 线程级规则命中：不发审批 item、不落 pending、直接执行（契约 §7）。
    #[derive(Debug)]
    struct PreapprovedBroker;
    #[async_trait]
    impl ApprovalBroker for PreapprovedBroker {
        async fn request(
            &self,
            _request: crate::approval::ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            panic!("规则命中时不该再问 broker");
        }

        async fn is_preapproved(&self, action: &str) -> bool {
            action.starts_with("write_")
        }
    }

    #[tokio::test]
    async fn preapproved_rule_skips_approval_item() {
        let tool = Arc::new(CountingTool::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            Arc::new(PreapprovedBroker),
            ["write_file".to_owned()],
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("write_file"),
                ModelResponse {
                    text: Some("改好了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("规则放行后应完成");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used.load(Ordering::SeqCst));
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "规则命中不该产生审批 item"
        );
    }

    /// 工具面声明的审批要求（`Tool::requires_approval`）：走的是工具声明，
    /// 不是 `ApprovalGate` 的守卫前缀（批次 12c 之后**没有插件工具**，
    /// 这条链路仍然服务任意自声明审批的工具）。
    #[derive(Debug, Default)]
    struct SurfaceGuardedTool {
        used: AtomicBool,
    }

    #[async_trait]
    impl Tool for SurfaceGuardedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(
                "surface_guarded_tool",
                "自声明审批的工具（测试用）",
            )
        }

        fn requires_approval(&self) -> bool {
            true
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.used.store(true, Ordering::SeqCst);
            Ok(ToolOutput::text("ran"))
        }
    }

    /// 守卫前缀为空：只有工具面声明能让插件工具被拦下（中断 → 不执行）。
    #[tokio::test]
    async fn gate_interrupts_tool_that_declares_approval_on_the_surface() {
        let tool = Arc::new(SurfaceGuardedTool::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            Arc::new(DenyAllBroker),
            Vec::<String>::new(),
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![tool_call_response(
                "surface_guarded_tool",
            )])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("中断不是引擎错误");
        assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
        assert!(!tool.used.load(Ordering::SeqCst), "未审批的工具不得执行");
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "工具面声明的审批要求必须真的问到用户"
        );
    }

    /// 规则放行（`is_preapproved` 恒真）后正常执行，不再中断。
    #[derive(Debug)]
    struct ApproveEverything;
    #[async_trait]
    impl ApprovalBroker for ApproveEverything {
        async fn request(
            &self,
            _request: crate::approval::ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            panic!("规则命中时不该再问 broker");
        }

        async fn is_preapproved(&self, _action: &str) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn gate_runs_surface_declared_tool_after_preapproval() {
        let tool = Arc::new(SurfaceGuardedTool::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            Arc::new(ApproveEverything),
            Vec::<String>::new(),
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("surface_guarded_tool"),
                ModelResponse {
                    text: Some("跑完了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);

        let outcome = engine.run(&mut ctx).await.expect("放行后应完成");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used.load(Ordering::SeqCst));
    }
}

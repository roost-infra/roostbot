//! 内置中间件：开箱即用的三个。
//!
//! 刻意保持"小"：复杂的（压缩、运行时上下文、工具面冻结）属于产品层，
//! 等真实需求出现再写，而不是现在猜。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use crate::approval::{ApprovalBroker, ApprovalId, ApprovalPreferences, ApprovalRequest};
use crate::event::AgentEvent;
use crate::message::{Message, ToolCall};
use crate::middleware::{Flow, Middleware, TurnCtx};
use crate::model::ModelResponse;
use roostbot_core::ActionKind;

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

/// 需要人工确认的动作。
///
/// ## 两道判据（`docs/design/permissions.md` §2）
///
/// 1. **动作分类**（[`ActionKind`]）：工具在工具面上声明自己的 kind
///    （[`crate::tool::Tool::action_kind`]，默认 `tool_approval`）。kind 不在
///    `guarded_actions` 里 → 不问。
/// 2. **工具名单**（只对 `tool_approval` 生效）：命中 `guarded` 前缀**或**
///    工具自己声明了 `requires_approval`（插件按清单里的高危权限声明）→ 要问。
///    参数级豁免（[`ApprovalExemption`]）可以再把它放行——例如 `publish_artifact`
///    的目标路径在工作区内（只有跨出工作区才是危险动作）。
///
/// 命中后还要过两道"用户已经允许过"的短路：
/// - **用户级永久允许**（[`ApprovalPreferences`]）：按 `ctx.user_id` 读偏好，
///   命中 → `Continue`，**不落审批行、不发 item**。求值只在提出调用时做一次。
/// - **线程级规则**（`broker.is_preapproved`）：`approve_always` 的落点。
///
/// ## 为什么不阻塞
///
/// 不再阻塞等人：落 pending 行 + `ApprovalRequested` item，然后返回
/// `Flow::Interrupt`，让回合**立刻**以 `Interrupted` 收尾（终态）。
///
/// 为什么不是"等 300 秒"（契约 `approvals.md` §5）：阻塞等待会把 run 槽位、
/// 准入与一个 SSE 订阅一起占死；用户点停止要等满超时才生效；前端不接作答时
/// 工具永远不执行。改成终态中断后，回合不占任何槽，作答接口负责**续跑**。
///
/// 批量：同一次 assistant 响应里可能有多个需要审批的调用。本中间件在**第一个**
/// 命中处就把本步**所有**需要审批的调用一起落成 pending、一起发 item，并放进
/// 同一个中断的 `payload.action_requests` 列表。`index` / `count` 给前端排版；
/// 作答仍然逐个推进（每个 `/answer` 结算一条、续跑一次）。
#[derive(Debug)]
pub struct ApprovalGate {
    broker: Arc<dyn ApprovalBroker>,
    guarded: Vec<String>,
    /// 默认弹卡的动作分类（`ROOSTBOT_GUARDED_ACTIONS`，见 `bot_resolver`）。
    guarded_actions: Vec<ActionKind>,
    /// 请求里携带的超时（秒），决定审批行的 `expires_at`。
    timeout_secs: u64,
    /// 用户级永久允许；`None` = 不读偏好（等价于每次都问）。
    preferences: Option<Arc<dyn ApprovalPreferences>>,
    /// 参数级豁免（`publish_artifact` 的工作区边界）。
    exemption: Option<Arc<dyn ApprovalExemption>>,
}

/// 参数级审批豁免：这次调用的**参数**表明它没有跨出边界。
///
/// 只有装配方知道工作区根目录（`roostbot-api` 在起跑时解析），所以判定以 trait
/// 注入。实现必须复用现有的路径边界判定（`LocalFs` 那一套），不要另写一份。
pub trait ApprovalExemption: Send + Sync + std::fmt::Debug {
    /// `true` = 这次调用不必问（例如发布到工作区内）。`false` = 沿用名单。
    fn exempt(&self, call: &ToolCall) -> bool;
}

impl ApprovalGate {
    #[must_use]
    pub fn new(broker: Arc<dyn ApprovalBroker>, guarded: impl IntoIterator<Item = String>) -> Self {
        Self {
            broker,
            guarded: guarded.into_iter().collect(),
            guarded_actions: ActionKind::DEFAULT_GUARDED.to_vec(),
            timeout_secs: 300,
            preferences: None,
            exemption: None,
        }
    }

    /// 显式设置请求超时（`ROOSTBOT_APPROVAL_TIMEOUT_SECS`，默认 300）。
    #[must_use]
    pub const fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// 覆盖默认弹卡的 kind 集合（`ROOSTBOT_GUARDED_ACTIONS`）。
    #[must_use]
    pub fn with_guarded_actions(mut self, guarded_actions: Vec<ActionKind>) -> Self {
        self.guarded_actions = guarded_actions;
        self
    }

    /// 接线用户级永久允许（`user_preferences.payload` 的两个严格布尔键）。
    #[must_use]
    pub fn with_preferences(mut self, preferences: Arc<dyn ApprovalPreferences>) -> Self {
        self.preferences = Some(preferences);
        self
    }

    /// 接线参数级豁免（`publish_artifact` 的工作区边界）。
    #[must_use]
    pub fn with_exemption(mut self, exemption: Arc<dyn ApprovalExemption>) -> Self {
        self.exemption = Some(exemption);
        self
    }

    /// 命中守卫前缀（配置侧的"哪些内置工具要问"）。
    fn matches_guarded(&self, tool: &str) -> bool {
        self.guarded
            .iter()
            .any(|prefix| tool.starts_with(prefix.as_str()))
    }

    /// `tool_approval` 这一类的工具级判据：工具面声明或守卫前缀。
    fn tool_needs_approval(&self, call: &ToolCall, surface: &crate::tool::ToolSurface) -> bool {
        if !(surface.requires_approval(&call.name) || self.matches_guarded(&call.name)) {
            return false;
        }
        // 参数表明没跨出边界：不问（工作区内发布）。
        !self
            .exemption
            .as_ref()
            .is_some_and(|exemption| exemption.exempt(call))
    }

    /// 这次调用要不要问；要问时返回它的动作分类。
    ///
    /// 顺序很重要（与方案 §4 的状态机一致）：
    /// 1. kind 不在守卫动作集合 → 不问；
    /// 2. `tool_approval` 再看工具名单 + 参数级豁免；
    /// 3. 用户偏好已允许该 kind → 不问；
    /// 4. 线程级规则已允许该工具 → 不问。
    async fn should_ask(
        &self,
        ctx: &TurnCtx<'_>,
        call: &ToolCall,
        surface: &crate::tool::ToolSurface,
    ) -> Option<ActionKind> {
        let kind = surface.action_kind(&call.name);
        if !self.guarded_actions.contains(&kind) {
            return None;
        }
        if kind == ActionKind::ToolApproval && !self.tool_needs_approval(call, surface) {
            return None;
        }
        if let (Some(preferences), Some(user_id)) = (&self.preferences, ctx.user_id.as_deref())
            && preferences.auto_approved(user_id, kind).await
        {
            return None;
        }
        if self.broker.is_preapproved(&call.name).await {
            return None;
        }
        Some(kind)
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
        // 当前调用不需要问 → 直接放行（批量里的其余调用由它们自己的 before_tool 决定；
        // 但在**第一个**命中处我们会把整步需要问的都一起落成 pending）。
        let Some(current_kind) = self.should_ask(ctx, call, surface).await else {
            return Flow::Continue;
        };

        // 本步所有需要审批的调用（含自己），按模型给出的顺序。
        // `step_tool_calls` 是引擎在每个派发循环开始前写入的**同一份**视图；
        // 之前已经执行过的调用要么不需要审批，要么已被规则放行（`should_ask`
        // 会再把它们筛掉一次，所以不会重复落行）。
        let mut candidates: Vec<(ToolCall, ActionKind)> = Vec::new();
        let mut seen_current = false;
        for candidate in ctx.step_tool_calls() {
            if candidate.id == call.id {
                seen_current = true;
            }
            if let Some(kind) = self.should_ask(ctx, candidate, surface).await {
                candidates.push((candidate.clone(), kind));
            }
        }
        if !seen_current {
            // 防御：当前调用不在快照里时至少问它自己。
            candidates.push((call.clone(), current_kind));
        }
        if candidates.is_empty() {
            candidates.push((call.clone(), current_kind));
        }

        let mut requests = Vec::with_capacity(candidates.len());
        for (candidate, kind) in candidates {
            let request = ApprovalRequest {
                id: ApprovalId::now(),
                kind,
                action: candidate.name.clone(),
                // 真实 tool_call id：续跑按它物化调用，历史因此对得上模型的
                // 那次 `tool_calls[*].id`（不再用审批 id 冒充）。
                tool_call_id: Some(candidate.id.clone()),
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
                kind,
                action: request.action.clone(),
                tool_call_id: request.tool_call_id.clone(),
                payload: request.payload.clone(),
            });
            requests.push(RequestEntry {
                approval_id: request.id,
                kind,
                call_id: candidate.id,
                action: request.action,
                args: request.payload,
                description: request.reason,
            });
        }

        // 中断 payload：既能只读"第一个"（旧前端），也能按列表渲染批量卡片。
        let first = &requests[0];
        Flow::Interrupt {
            // 中断原因与动作分类同值：`tool_approval` 对旧前端逐字不变。
            reason: first.kind.as_str().to_owned(),
            payload: serde_json::json!({
                "kind": first.kind.as_str(),
                "approval_id": first.approval_id.to_string(),
                "action": first.action,
                "tool_call_id": first.call_id,
                "reason": first.description,
                "payload": first.args,
                // 批量排版：这一批里的位置（0 起）与总数；作答仍按 approval_id 逐个进行。
                "index": 0,
                "count": requests.len(),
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
/// 字段名对齐前端契约：`kind` / `action` / `tool_call_id` / `args` / `description`；
/// `approval_id` 就是作答时的 `{approval_id}`，`tool_call_id` 是模型那次
/// tool_call 的真实 id（前端用它把卡片和这次调用对上）。
#[derive(Debug, Clone)]
struct RequestEntry {
    approval_id: ApprovalId,
    kind: ActionKind,
    call_id: String,
    action: String,
    args: serde_json::Value,
    description: String,
}

impl RequestEntry {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "approval_id": self.approval_id.to_string(),
            "kind": self.kind.as_str(),
            "action": self.action,
            "tool_call_id": self.call_id,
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
        assert_eq!(opened[0].kind, ActionKind::ToolApproval);
        assert_eq!(
            opened[0].tool_call_id.as_deref(),
            Some("c1"),
            "审批行必须带真实 tool_call id（续跑按它配对）"
        );
        assert_eq!(payload["approval_id"], opened[0].id.to_string());
        assert_eq!(payload["tool_call_id"], "c1");
        assert_eq!(payload["action"], "write_file");
        assert_eq!(payload["kind"], "tool_approval");
        assert_eq!(payload["index"], 0);
        assert_eq!(payload["count"], 1);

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
        assert_eq!(requests[0]["tool_call_id"], "c1");
        assert_eq!(requests[1]["tool_call_id"], "c2");
        assert_eq!(requests[0]["kind"], "tool_approval");
        assert_eq!(requests[1]["kind"], "tool_approval");
        assert_eq!(requests[0]["args"]["path"], "a.txt");
        assert_eq!(requests[1]["args"]["path"], "b.txt");
        // 批量排版：一个中断里 index=0、count=2（前端把两张卡画在同一个 interrupt 下）。
        assert_eq!(payload["index"], 0);
        assert_eq!(payload["count"], 2);
        // 卡片按审批 id 作答，所以两条的审批 id 必须是它们自己的行。
        let opened = broker.opened();
        assert_eq!(requests[0]["approval_id"], opened[0].id.to_string());
        assert_eq!(requests[1]["approval_id"], opened[1].id.to_string());
        assert_eq!(opened[0].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(opened[1].tool_call_id.as_deref(), Some("c2"));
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

    // ------------------------------------------------- P1/P2：动作分类 + 用户偏好

    /// 声明非 `tool_approval` 分类的假工具（`workspace_create` / `delegate`）。
    #[derive(Debug)]
    struct KindTool {
        name: &'static str,
        kind: ActionKind,
        used: AtomicBool,
    }

    impl KindTool {
        fn new(name: &'static str, kind: ActionKind) -> Arc<Self> {
            Arc::new(Self {
                name,
                kind,
                used: AtomicBool::new(false),
            })
        }
    }

    #[async_trait]
    impl Tool for KindTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(self.name, "结构动作（测试用）")
        }

        fn action_kind(&self) -> ActionKind {
            self.kind
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.used.store(true, Ordering::SeqCst);
            Ok(ToolOutput::text("done"))
        }
    }

    /// 测试用用户偏好：固定允许一组 kind。
    #[derive(Debug, Default)]
    struct TestPreferences {
        allowed: Vec<ActionKind>,
    }

    #[async_trait]
    impl crate::approval::ApprovalPreferences for TestPreferences {
        async fn auto_approved(&self, _user_id: &str, kind: ActionKind) -> bool {
            self.allowed.contains(&kind)
        }
    }

    /// 测试用参数级豁免：参数里 `path` 落在"工作区内"（`inside*`）就免审批。
    #[derive(Debug, Default)]
    struct InsideOnly;

    impl ApprovalExemption for InsideOnly {
        fn exempt(&self, call: &ToolCall) -> bool {
            call.args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|path| path.starts_with("inside"))
        }
    }

    fn one_call(name: &str, args: serde_json::Value) -> ModelResponse {
        ModelResponse {
            tool_calls: vec![ToolCall {
                id: "call_00_real".to_owned(),
                name: name.to_owned(),
                args,
            }],
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    /// `write_file` 已不在默认守卫名单里（沙箱执行面）：不落审批行、直接执行。
    #[tokio::test]
    async fn unguarded_write_file_runs_without_an_approval_row() {
        let tool = Arc::new(CountingTool::default());
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            broker.clone(),
            ["publish_artifact".to_owned()],
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                tool_call_response("write_file"),
                ModelResponse {
                    text: Some("写好了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);

        let outcome = engine.run(&mut turn_ctx).await.expect("不应中断");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used.load(Ordering::SeqCst));
        assert!(broker.opened().is_empty(), "不该落审批行");
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "不该发审批 item"
        );
    }

    /// `workspace_create` 默认要问；用户偏好 `true` 时不落行、不发给 item。
    #[tokio::test]
    async fn workspace_create_kind_asks_unless_the_user_preference_allows_it() {
        // 默认（无偏好）：kind 在守卫动作集合里 → 中断。
        let tool = KindTool::new("manage_workspaces", ActionKind::WorkspaceCreate);
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            broker.clone(),
            Vec::<String>::new(),
        )));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![one_call(
                "manage_workspaces",
                json!({"name": "research"}),
            )])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink).with_user_id(Some("user-1".to_owned()));
        let outcome = engine.run(&mut turn_ctx).await.expect("中断不是错误");
        let EngineOutcome::Interrupted { payload, .. } = outcome else {
            panic!("workspace_create 默认应中断，得到 {outcome:?}");
        };
        assert!(!tool.used.load(Ordering::SeqCst));
        let opened = broker.opened();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].kind, ActionKind::WorkspaceCreate);
        assert_eq!(payload["kind"], "workspace_create");
        assert_eq!(payload["action_requests"][0]["kind"], "workspace_create");

        // 偏好 true：直接 Continue，不落行、不发 item。
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        let gate = ApprovalGate::new(broker.clone(), Vec::<String>::new()).with_preferences(
            Arc::new(TestPreferences {
                allowed: vec![ActionKind::WorkspaceCreate],
            }),
        );
        chain.push(Arc::new(gate));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                one_call("manage_workspaces", json!({"name": "research"})),
                ModelResponse {
                    text: Some("建好了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink).with_user_id(Some("user-1".to_owned()));
        let outcome = engine.run(&mut turn_ctx).await.expect("偏好命中应完成");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used.load(Ordering::SeqCst), "偏好命中后工具真的执行");
        assert!(broker.opened().is_empty(), "偏好命中不落审批行");
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "偏好命中不发审批 item"
        );
    }

    /// `delegate` 的判定路径与 `workspace_create` 同形；没有 user_id 时不读偏好（仍问）。
    #[tokio::test]
    async fn delegate_asks_when_there_is_no_user_context() {
        let tool = KindTool::new("delegate_task", ActionKind::Delegate);
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        let gate = ApprovalGate::new(broker.clone(), Vec::<String>::new()).with_preferences(
            Arc::new(TestPreferences {
                allowed: vec![ActionKind::Delegate],
            }),
        );
        chain.push(Arc::new(gate));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![one_call(
                "delegate_task",
                json!({"analyst": "pe"}),
            )])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);
        let outcome = engine.run(&mut turn_ctx).await.expect("中断不是错误");
        assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
        assert_eq!(broker.opened().len(), 1);
        assert_eq!(broker.opened()[0].kind, ActionKind::Delegate);
    }

    /// `guarded_actions` 覆盖：kind 被排除后即使工具声明了它也不问。
    #[tokio::test]
    async fn unguarded_action_kind_never_asks() {
        let tool = KindTool::new("delegate_task", ActionKind::Delegate);
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        let gate = ApprovalGate::new(broker.clone(), Vec::<String>::new())
            .with_guarded_actions(vec![ActionKind::ToolApproval]);
        chain.push(Arc::new(gate));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                one_call("delegate_task", json!({})),
                ModelResponse {
                    text: Some("交出去了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);
        let outcome = engine.run(&mut turn_ctx).await.expect("不应中断");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(broker.opened().is_empty());
    }

    /// `publish_artifact` 的参数级边界：工作区内发布不问，跨出工作区才问。
    #[tokio::test]
    async fn publish_artifact_inside_the_workspace_is_exempt() {
        // 工作区内：exemption 命中 → 直接执行。
        let tool = KindTool::new("publish_artifact", ActionKind::ToolApproval);
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        let gate = ApprovalGate::new(broker.clone(), ["publish_artifact".to_owned()])
            .with_exemption(Arc::new(InsideOnly));
        chain.push(Arc::new(gate));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                one_call("publish_artifact", json!({"path": "inside/report.md"})),
                ModelResponse {
                    text: Some("发出去了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);
        let outcome = engine.run(&mut turn_ctx).await.expect("工作区内不该中断");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used.load(Ordering::SeqCst));
        assert!(broker.opened().is_empty(), "工作区内发布不落审批行");

        // 跨出工作区：exemption 不命中 → 中断 + 落行。
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        let gate = ApprovalGate::new(broker.clone(), ["publish_artifact".to_owned()])
            .with_exemption(Arc::new(InsideOnly));
        chain.push(Arc::new(gate));
        let tool = KindTool::new("publish_artifact", ActionKind::ToolApproval);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![one_call(
                "publish_artifact",
                json!({"path": "/tmp/outside.md"}),
            )])),
            registry_with(tool.clone()),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);
        let outcome = engine.run(&mut turn_ctx).await.expect("中断不是错误");
        assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
        assert!(!tool.used.load(Ordering::SeqCst));
        assert_eq!(broker.opened().len(), 1);
        assert_eq!(broker.opened()[0].action, "publish_artifact");
    }

    /// 沙箱执行面：`write_file` / `run_command` 都不产生审批行（边界交给 sandbox policy）。
    #[tokio::test]
    async fn sandbox_surface_never_asks_for_write_file_or_run_command() {
        let write = KindTool::new("write_file", ActionKind::ToolApproval);
        let run = KindTool::new("run_command", ActionKind::ToolApproval);
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        // 沙箱面的名单：只有 publish_artifact（`guarded_tools_from_config(None, false)`）。
        chain.push(Arc::new(ApprovalGate::new(
            broker.clone(),
            ["publish_artifact".to_owned()],
        )));
        let registry = ToolRegistry::new();
        registry.register(write.clone());
        registry.register(run.clone());
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                ModelResponse {
                    tool_calls: vec![
                        ToolCall {
                            id: "c_write".to_owned(),
                            name: "write_file".to_owned(),
                            args: json!({"path": "a.txt"}),
                        },
                        ToolCall {
                            id: "c_run".to_owned(),
                            name: "run_command".to_owned(),
                            args: json!({"command": "ls"}),
                        },
                    ],
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
                ModelResponse {
                    text: Some("都做完了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            Arc::new(registry),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);
        let outcome = engine.run(&mut turn_ctx).await.expect("沙箱面不该中断");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(write.used.load(Ordering::SeqCst));
        assert!(run.used.load(Ordering::SeqCst));
        assert!(broker.opened().is_empty(), "沙箱面不该落审批行");
    }

    /// 本地执行面：`run_command` / `execute_code` 被加回名单，仍然弹卡。
    #[tokio::test]
    async fn local_surface_still_asks_for_run_command_and_execute_code() {
        let run = KindTool::new("run_command", ActionKind::ToolApproval);
        let code = KindTool::new("execute_code", ActionKind::ToolApproval);
        let broker = Arc::new(RecordingBroker::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            broker.clone(),
            [
                "publish_artifact".to_owned(),
                "run_command".to_owned(),
                "execute_code".to_owned(),
            ],
        )));
        let registry = ToolRegistry::new();
        registry.register(run.clone());
        registry.register(code.clone());
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![ModelResponse {
                tool_calls: vec![
                    ToolCall {
                        id: "c_run".to_owned(),
                        name: "run_command".to_owned(),
                        args: json!({"command": "rm -rf build"}),
                    },
                    ToolCall {
                        id: "c_code".to_owned(),
                        name: "execute_code".to_owned(),
                        args: json!({"code": "print(1)"}),
                    },
                ],
                usage: Usage::default(),
                ..ModelResponse::default()
            }])),
            Arc::new(registry),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut turn_ctx = ctx(&sink);
        let outcome = engine.run(&mut turn_ctx).await.expect("中断不是错误");
        assert!(matches!(outcome, EngineOutcome::Interrupted { .. }));
        assert!(!run.used.load(Ordering::SeqCst));
        assert!(!code.used.load(Ordering::SeqCst));
        let opened = broker.opened();
        assert_eq!(opened.len(), 2, "两条调用各落一条 pending");
        assert_eq!(opened[0].action, "run_command");
        assert_eq!(opened[1].action, "execute_code");
        assert_eq!(opened[0].tool_call_id.as_deref(), Some("c_run"));
    }
}

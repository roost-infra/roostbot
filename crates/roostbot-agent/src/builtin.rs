//! 内置中间件：开箱即用的三个。
//!
//! 刻意保持"小"：复杂的（压缩、运行时上下文、工具面冻结）属于产品层，
//! 等真实需求出现再写，而不是现在猜。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use crate::approval::{ApprovalBroker, ApprovalDecision, ApprovalId, ApprovalRequest};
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
/// 执行前问 `ApprovalBroker`；拒绝则整回合 `Stop`（不是"跳过这一个工具"——
/// 用户拒绝意味着不该继续）。
///
/// 放行规则的判定顺序（契约 `approvals.md` §5/§7）：
/// 1. 本回合内选过 `ApproveAlways` 的工具 → 不问；
/// 2. broker 的线程级规则 `is_preapproved` 命中 → 不问、也不发 item；
/// 3. 否则发 `ApprovalRequested` → 等 broker → 发 `ApprovalResolved`。
#[derive(Debug)]
pub struct ApprovalGate {
    broker: Arc<dyn ApprovalBroker>,
    guarded: Vec<String>,
    /// 请求里携带的超时（秒），与 broker 的实际等待上限保持一致。
    timeout_secs: u64,
    /// 用户选了 `ApproveAlways` 之后，本次回合内这些工具不再询问。
    always: std::sync::Mutex<Vec<String>>,
}

impl ApprovalGate {
    #[must_use]
    pub fn new(broker: Arc<dyn ApprovalBroker>, guarded: impl IntoIterator<Item = String>) -> Self {
        Self {
            broker,
            guarded: guarded.into_iter().collect(),
            timeout_secs: 300,
            always: std::sync::Mutex::new(Vec::new()),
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

    fn is_always(&self, tool: &str) -> bool {
        self.always
            .lock()
            .expect("锁未被毒化")
            .iter()
            .any(|name| name == tool)
    }

    /// 是否要问用户：**工具面声明**（插件高危权限）或守卫前缀，二者取或；
    /// 本回合已选 `ApproveAlways` 的一律不问。
    fn needs_approval(&self, tool: &str, surface: &crate::tool::ToolSurface) -> bool {
        if self.is_always(tool) {
            return false;
        }
        surface.requires_approval(tool) || self.matches_guarded(tool)
    }
}

/// 审批结论的线上字符串，必须与 `ItemKind::ApprovalRequest.decision` 的取值一致。
fn decision_label(decision: &ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::Approve => "approve",
        ApprovalDecision::ApproveAlways => "approve_always",
        // 契约 §5：超时 = 拒绝，但语义要能区分（`timeout` 而不是 `deny`）。
        ApprovalDecision::Deny { reason } if reason == crate::approval::TIMEOUT_REASON => "timeout",
        ApprovalDecision::Deny { .. } => "deny",
    }
}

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

        let request = ApprovalRequest {
            id: ApprovalId::now(),
            action: call.name.clone(),
            reason: format!("工具 {} 需要确认", call.name),
            payload: call.args.clone(),
            timeout_secs: self.timeout_secs,
        };
        let approval_id = request.id;
        ctx.emit(AgentEvent::ApprovalRequested {
            approval_id,
            action: request.action.clone(),
            payload: request.payload.clone(),
        });

        match self.broker.request(request).await {
            Ok(decision) => {
                // 先让前端把审批框收敛到最终状态（同一个 item id），再决定是否继续。
                ctx.emit(AgentEvent::ApprovalResolved {
                    approval_id,
                    decision: decision_label(&decision).to_owned(),
                });
                match decision {
                    ApprovalDecision::Approve => Flow::Continue,
                    ApprovalDecision::ApproveAlways => {
                        self.always
                            .lock()
                            .expect("锁未被毒化")
                            .push(call.name.clone());
                        Flow::Continue
                    }
                    ApprovalDecision::Deny { reason }
                        if reason == crate::approval::TIMEOUT_REASON =>
                    {
                        // 契约 §5：工具不执行，回给模型的理由是"未在时限内确认"。
                        Flow::Stop {
                            reason: format!("用户未在时限内确认 {}，已拒绝执行", call.name),
                        }
                    }
                    ApprovalDecision::Deny { reason }
                        if reason == crate::approval::CANCELLED_REASON =>
                    {
                        // 用户取消：工具没执行，回合按"已取消"收尾。
                        Flow::Stop {
                            reason: format!("已取消，未执行 {}", call.name),
                        }
                    }
                    ApprovalDecision::Deny { reason } if reason.trim().is_empty() => {
                        // 数据库 broker 只回"拒绝"：用户填的原因没有落库（契约 §2 的表
                        // 没有该列），不能留下"用户拒绝执行 X："这种半句话。
                        Flow::Stop {
                            reason: format!("用户拒绝执行 {}", call.name),
                        }
                    }
                    ApprovalDecision::Deny { reason } => Flow::Stop {
                        reason: format!("用户拒绝执行 {}：{reason}", call.name),
                    },
                }
            }
            Err(err) => Flow::Stop {
                reason: format!("审批失败：{err}"),
            },
        }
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;
    use crate::approval::{ApprovalBroker, ApprovalDecision, ApprovalError, DenyAllBroker};
    use crate::engine::{Engine, EngineOutcome};
    use crate::event::{AgentScope, AgentStatus};
    use crate::message::ToolCall;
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

    /// 接线断言：guarded 工具被拒时，回合 `Stop`，工具**没有执行**，
    /// 且审批 item 先 requested 后 resolved（同一 approval id）。
    #[tokio::test]
    async fn gate_blocks_guarded_tool() {
        let tool = Arc::new(CountingTool::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            Arc::new(DenyAllBroker),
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

        let outcome = engine.run(&mut ctx).await.expect("拒绝不是引擎错误");
        assert!(
            matches!(outcome, EngineOutcome::Stopped { .. }),
            "拒绝应让回合 Stop，得到 {outcome:?}"
        );
        assert!(!tool.used.load(Ordering::SeqCst), "被拒绝的工具绝不能执行");

        let events = sink.events();
        let requested = events.iter().find_map(|event| match event {
            AgentEvent::ApprovalRequested { approval_id, .. } => Some(*approval_id),
            _ => None,
        });
        let resolved = events.iter().find_map(|event| match event {
            AgentEvent::ApprovalResolved {
                approval_id,
                decision,
            } => Some((*approval_id, decision.clone())),
            _ => None,
        });
        let (resolved_id, decision) = resolved.expect("拒绝后必须发 ApprovalResolved");
        assert_eq!(requested, Some(resolved_id), "两个事件必须指向同一个审批");
        assert_eq!(decision, "deny");
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished {
                status: AgentStatus::Cancelled,
                ..
            })
        ));
    }

    /// 线程级规则命中：不发审批 item，直接执行（契约 §7 "先查规则表，命中则跳过询问"）。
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

    fn approve_all() -> Arc<dyn ApprovalBroker> {
        #[derive(Debug)]
        struct ApproveBroker;

        #[async_trait]
        impl ApprovalBroker for ApproveBroker {
            async fn request(
                &self,
                _request: crate::approval::ApprovalRequest,
            ) -> Result<ApprovalDecision, ApprovalError> {
                Ok(ApprovalDecision::Approve)
            }
        }

        Arc::new(ApproveBroker)
    }

    /// 守卫前缀为空：只有工具面声明能让插件工具被拦下（拒绝 → 不执行）。
    #[tokio::test]
    async fn gate_blocks_tool_that_declares_approval_on_the_surface() {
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

        let outcome = engine.run(&mut ctx).await.expect("拒绝不是引擎错误");
        assert!(matches!(outcome, EngineOutcome::Stopped { .. }));
        assert!(!tool.used.load(Ordering::SeqCst), "未审批的工具不得执行");
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "工具面声明的审批要求必须真的问到用户"
        );
    }

    /// 同一工具、同一个 broker 放行后正常执行。
    #[tokio::test]
    async fn gate_runs_surface_declared_tool_after_approval() {
        let tool = Arc::new(SurfaceGuardedTool::default());
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(ApprovalGate::new(
            approve_all(),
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

        let outcome = engine.run(&mut ctx).await.expect("批准后应完成");
        assert!(matches!(outcome, EngineOutcome::Completed { .. }));
        assert!(tool.used.load(Ordering::SeqCst));
    }
}

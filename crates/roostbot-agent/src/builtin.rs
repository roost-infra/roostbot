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
/// 命中 `guarded` 前缀的工具在执行前问 `ApprovalBroker`；
/// 拒绝则整回合 `Stop`（不是"跳过这一个工具"——用户拒绝意味着不该继续）。
#[derive(Debug)]
pub struct ApprovalGate {
    broker: Arc<dyn ApprovalBroker>,
    guarded: Vec<String>,
    /// 用户选了 `ApproveAlways` 之后，本次回合内这些工具不再询问。
    always: std::sync::Mutex<Vec<String>>,
}

impl ApprovalGate {
    #[must_use]
    pub fn new(broker: Arc<dyn ApprovalBroker>, guarded: impl IntoIterator<Item = String>) -> Self {
        Self {
            broker,
            guarded: guarded.into_iter().collect(),
            always: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn needs_approval(&self, tool: &str) -> bool {
        let always = self.always.lock().expect("锁未被毒化");
        if always.iter().any(|name| name == tool) {
            return false;
        }
        self.guarded
            .iter()
            .any(|prefix| tool.starts_with(prefix.as_str()))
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
        _surface: &crate::tool::ToolSurface,
    ) -> Flow {
        if !self.needs_approval(&call.name) {
            return Flow::Continue;
        }

        let request = ApprovalRequest {
            id: ApprovalId::now(),
            action: call.name.clone(),
            reason: format!("工具 {} 需要确认", call.name),
            payload: call.args.clone(),
            timeout_secs: 300,
        };
        ctx.emit(AgentEvent::ApprovalRequested {
            approval_id: request.id,
            action: request.action.clone(),
            payload: request.payload.clone(),
        });

        match self.broker.request(request).await {
            Ok(ApprovalDecision::Approve) => Flow::Continue,
            Ok(ApprovalDecision::ApproveAlways) => {
                self.always
                    .lock()
                    .expect("锁未被毒化")
                    .push(call.name.clone());
                Flow::Continue
            }
            Ok(ApprovalDecision::Deny { reason }) => Flow::Stop {
                reason: format!("用户拒绝执行 {}：{reason}", call.name),
            },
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

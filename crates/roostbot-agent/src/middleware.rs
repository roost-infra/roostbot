//! 中间件：只有 6 个钩子。
//!
//! 顺序即语义：注册顺序 = 执行顺序（`after_*` 反向执行，与洋葱模型一致）。

use std::sync::Arc;

use async_trait::async_trait;

use crate::event::{AgentEvent, AgentScope};
use crate::message::Message;
use crate::model::{ModelRequest, ModelResponse};
use crate::sink::AgentSink;
use crate::tool::{ToolOutput, ToolSurface};

/// 钩子的返回值。
#[derive(Debug, Clone, PartialEq)]
pub enum Flow {
    Continue,
    Stop {
        reason: String,
    },
    Interrupt {
        reason: String,
        payload: serde_json::Value,
    },
    /// **挂起（park）**：回合结束，但语义上"还没跑完"——执行方会在外部条件
    /// 满足后**续跑**（tool result 由续跑回合注入，见 `ResumeCall::completed`）。
    ///
    /// 与 [`Self::Interrupt`] 的区别：
    /// - `Interrupt` 等人（审批），续跑要做的事由外部决定；
    /// - `Park` 等的是**另一个 run 的终态**（子代理），执行方已经在 DB 记下
    ///   依赖行，续跑时只需要把这个工具调用的结果补进历史。
    ///
    /// 语义只在 `before_tool` 上有意义：它发生在 `ToolCallStarted` 之前，
    /// 所以历史里不会留下一条"没有结果的工具调用"。其它钩子返回它时，引擎
    /// 按同样的终态收尾（保留给将来的异步等待）。
    Park {
        reason: String,
        payload: serde_json::Value,
    },
    /// **拒绝这一次调用**：不执行工具，把 `reason` 作为**失败结果**立刻回给
    /// 模型，回合继续跑（issue #189 的重复调用守卫）。
    ///
    /// 与其它终态的区别：
    /// - `Stop` / `Interrupt` / `Park` 都是**回合级**的（回合就此结束）；
    /// - `Refuse` 是**调用级**的：只有这一次调用失败，本步其余调用照常执行，
    ///   模型下一步看得到"为什么被拒"，因此能换参数继续。
    ///
    /// 语义只在 `before_tool` 上有意义——别处没有"这一次调用"可拒绝，引擎按
    /// `Continue` 处理。`ToolCallStarted` / `ToolCallFinished(ok=false)` 照发，
    /// 所以历史里这一对仍然是完整的（不会留下没有结果的 tool_call）。
    Refuse {
        reason: String,
    },
}

impl Flow {
    #[must_use]
    pub const fn is_continue(&self) -> bool {
        matches!(self, Self::Continue)
    }
}

/// 回合上下文：中间件读写状态、发事件的唯一入口。
pub struct TurnCtx<'a> {
    pub scope: AgentScope,
    pub step: u32,
    pub messages: Vec<Message>,
    /// 本回合的身份带来的**记忆范围**（bot 的 `memory_scopes`）。
    ///
    /// 这是"这一轮的身份能看见哪些记忆"的运行时载体：`workspace` = 只工作区记忆，
    /// `user` = 跨工作区的用户记忆，空 = 没有 bot 身份（legacy，不限制）。
    ///
    /// 装配方（`roostbot-api` 的 `turn_workspace_fs`）按它裁剪挂载点：不在集合里的
    /// `.agents/*` 层读 404、写 403 `memory_scope_denied`
    /// （见 `roostbot-tools/src/fs/composite.rs`）。引擎本身不做路径判断——
    /// 隔离在**装配期**成形，工具层只看见被裁过的树。
    pub memory_scopes: Vec<String>,
    /// 本回合的**用户**（线程所有者）。审批中间件用它读用户级永久允许。
    ///
    /// 为什么在 `TurnCtx` 而不是 scope：scope 是"事件属于谁"（线程/回合），
    /// 用户是**权限主体**；两者生命周期不同（一条线程可以换发送者，房间回合尤其
    /// 如此），审批门只认线程所有者。`None` = 没有用户上下文（legacy/测试），
    /// 此时不读偏好（等价于"每次问"）。
    pub user_id: Option<String>,
    /// 本步模型响应里的**全部**工具调用（引擎在派发前写入，下一步被覆盖）。
    ///
    /// 审批中间件用它把"同一次 assistant 响应里需要审批的多个调用"收进
    /// **一个**中断的 payload（`action_requests` 列表），而不是逐个中断——
    /// 逐个中断时，第一个被批准之后其余调用已经从内存里消失，用户再也看不到
    /// 它们（见 [`crate::builtin::ApprovalGate`]）。
    step_tool_calls: Vec<crate::message::ToolCall>,
    sink: &'a dyn AgentSink,
    seq: u64,
    /// 回合边界取走的 queued prompt（由引擎写入，起跑方 `spawn_run` 读走）。
    ///
    /// 放在 `TurnCtx` 而不是 `EngineOutcome`：终态枚举的每个变体都被大量测试
    /// 与调用方匹配，加字段会波及无关代码；这里只在"引擎结束之后、起跑方
    /// 决定要不要开新回合"这一小段被读到。
    next_turn: Option<crate::inbox::InboxMessage>,
}

impl<'a> TurnCtx<'a> {
    #[must_use]
    pub const fn new(scope: AgentScope, messages: Vec<Message>, sink: &'a dyn AgentSink) -> Self {
        Self {
            scope,
            step: 0,
            messages,
            memory_scopes: Vec::new(),
            user_id: None,
            step_tool_calls: Vec::new(),
            sink,
            seq: 0,
            next_turn: None,
        }
    }

    /// 引擎在派发一步的工具调用之前写入（同一步的 `before_tool` 因此看得到全部）。
    pub(crate) fn set_step_tool_calls(&mut self, calls: Vec<crate::message::ToolCall>) {
        self.step_tool_calls = calls;
    }

    /// 本步模型响应里的全部工具调用（按模型给出的顺序）。
    #[must_use]
    pub fn step_tool_calls(&self) -> &[crate::message::ToolCall] {
        &self.step_tool_calls
    }

    /// 带上本回合的记忆范围（bot 身份决定，见字段文档）。
    #[must_use]
    pub fn with_memory_scopes(mut self, memory_scopes: Vec<String>) -> Self {
        self.memory_scopes = memory_scopes;
        self
    }

    /// 带上本回合的权限主体（线程所有者）；审批门据此读用户级永久允许。
    #[must_use]
    pub fn with_user_id(mut self, user_id: Option<String>) -> Self {
        self.user_id = user_id;
        self
    }

    /// 引擎在回合边界取到一条 queued prompt 时调用。
    pub(crate) fn set_next_turn(&mut self, next: crate::inbox::InboxMessage) {
        self.next_turn = Some(next);
    }

    /// 起跑方取走回合边界取到的 queued prompt。
    ///
    /// 返回 `Some` = 本回合结束后要**立刻开一个新回合**（内容就是它）；
    /// `None` = 没有排队的新回合（失败 / 被打断 / 被中间件 Stop 都不会有）。
    pub fn take_next_turn(&mut self) -> Option<crate::inbox::InboxMessage> {
        self.next_turn.take()
    }

    /// 发一个内部事件，自动带序号。
    pub fn emit(&mut self, event: AgentEvent) {
        self.seq += 1;
        self.sink
            .emit(crate::event::AgentEventRecord::new(self.seq, event));
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }
}

#[async_trait]
pub trait Middleware: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;

    async fn before_turn(&self, _ctx: &mut TurnCtx<'_>) -> Flow {
        Flow::Continue
    }

    async fn before_model(&self, _ctx: &mut TurnCtx<'_>, _request: &mut ModelRequest) -> Flow {
        Flow::Continue
    }

    async fn after_model(&self, _ctx: &mut TurnCtx<'_>, _response: &mut ModelResponse) -> Flow {
        Flow::Continue
    }

    /// 每个工具调用**之前**。审批、限流、工具面校验都挂这里。
    ///
    /// `surface` 是本步开始时的工具面快照——与广告给模型的签名、引擎实际执行的
    /// 工具是**同一份**视图。中间件要判断"这个工具本步存在吗"时读它，而不是
    /// registry：registry 可能已被本步内的注册/注销改动。
    async fn before_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        _call: &crate::message::ToolCall,
        _surface: &ToolSurface,
    ) -> Flow {
        Flow::Continue
    }

    /// 每个**成功**的工具调用**之后**。
    ///
    /// `output` 是 `&mut ToolOutput`：中间件可以往回给模型的正文里追加一段
    /// （例如 verify 中间件的编译检查结果），引擎会在发 `ToolCallFinished` /
    /// 写 `tool_result` 之前用改过的内容。工具已经执行完，这里**不能**把它
    /// 变成失败——要阻止后续动作请返回 `Flow`。
    async fn after_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        _call_id: &str,
        _output: &mut ToolOutput,
    ) -> Flow {
        Flow::Continue
    }

    async fn after_turn(&self, _ctx: &TurnCtx<'_>) {}
}

/// 有序中间件链。
#[derive(Debug, Default, Clone)]
pub struct MiddlewareChain {
    items: Vec<Arc<dyn Middleware>>,
}

impl MiddlewareChain {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, middleware: Arc<dyn Middleware>) {
        self.items.push(middleware);
    }

    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.items.iter().map(|m| m.name()).collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub async fn before_turn(&self, ctx: &mut TurnCtx<'_>) -> Flow {
        for middleware in &self.items {
            let flow = middleware.before_turn(ctx).await;
            // `Flow::Refuse` 只在 `before_tool` 上有意义（调用级拒绝）：别处
            // 没有"这一次调用"可拒绝，按 `Continue` 处理，**不能**在这里提前
            // 返回——否则后面的中间件（可能返回 Stop）根本没机会跑。
            if !flow.is_continue() && !matches!(flow, Flow::Refuse { .. }) {
                return flow;
            }
        }
        Flow::Continue
    }

    pub async fn before_model(&self, ctx: &mut TurnCtx<'_>, request: &mut ModelRequest) -> Flow {
        for middleware in &self.items {
            let flow = middleware.before_model(ctx, request).await;
            // `Flow::Refuse` 只在 `before_tool` 上有意义（调用级拒绝）：别处
            // 没有"这一次调用"可拒绝，按 `Continue` 处理，**不能**在这里提前
            // 返回——否则后面的中间件（可能返回 Stop）根本没机会跑。
            if !flow.is_continue() && !matches!(flow, Flow::Refuse { .. }) {
                return flow;
            }
        }
        Flow::Continue
    }

    pub async fn after_model(&self, ctx: &mut TurnCtx<'_>, response: &mut ModelResponse) -> Flow {
        for middleware in &self.items {
            let flow = middleware.after_model(ctx, response).await;
            // `Flow::Refuse` 只在 `before_tool` 上有意义（调用级拒绝）：别处
            // 没有"这一次调用"可拒绝，按 `Continue` 处理，**不能**在这里提前
            // 返回——否则后面的中间件（可能返回 Stop）根本没机会跑。
            if !flow.is_continue() && !matches!(flow, Flow::Refuse { .. }) {
                return flow;
            }
        }
        Flow::Continue
    }

    pub async fn before_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call: &crate::message::ToolCall,
        surface: &ToolSurface,
    ) -> Flow {
        for middleware in &self.items {
            let flow = middleware.before_tool(ctx, call, surface).await;
            if !flow.is_continue() {
                return flow;
            }
        }
        Flow::Continue
    }

    pub async fn after_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call_id: &str,
        output: &mut ToolOutput,
    ) -> Flow {
        for middleware in &self.items {
            let flow = middleware.after_tool(ctx, call_id, output).await;
            // `Flow::Refuse` 只在 `before_tool` 上有意义（调用级拒绝）：别处
            // 没有"这一次调用"可拒绝，按 `Continue` 处理，**不能**在这里提前
            // 返回——否则后面的中间件（可能返回 Stop）根本没机会跑。
            if !flow.is_continue() && !matches!(flow, Flow::Refuse { .. }) {
                return flow;
            }
        }
        Flow::Continue
    }

    /// 反向执行：内层先收尾，外层后收尾。
    pub async fn after_turn(&self, ctx: &TurnCtx<'_>) {
        for middleware in self.items.iter().rev() {
            middleware.after_turn(ctx).await;
        }
    }
}

//! 中间件：只有 6 个钩子。
//!
//! 对应 dsalpha 的 43 个中间件按挂载点归并后的结果，见 `docs/adr/0002-own-agent-loop.md`。
//! 顺序即语义：注册顺序 = 执行顺序（`after_*` 反向执行，与洋葱模型一致）。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Event, Frame, Lane};

use crate::message::Message;
use crate::model::{ModelRequest, ModelResponse};
use crate::sink::EventSink;
use crate::tool::ToolOutput;

/// 钩子的返回值。
#[derive(Debug, Clone, PartialEq)]
pub enum Flow {
    /// 继续往下走。
    Continue,
    /// 正常结束本回合（不再调模型）。
    Stop { reason: String },
    /// 暂停等人工确认。回合在此结束，由外部 resume。
    Interrupt {
        reason: String,
        payload: serde_json::Value,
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
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub lane: Lane,
    pub step: u32,
    pub messages: Vec<Message>,
    sink: &'a dyn EventSink,
    seq: u64,
}

impl<'a> TurnCtx<'a> {
    #[must_use]
    pub const fn new(
        thread_id: ThreadId,
        run_id: RunId,
        lane: Lane,
        messages: Vec<Message>,
        sink: &'a dyn EventSink,
    ) -> Self {
        Self {
            thread_id,
            run_id,
            lane,
            step: 0,
            messages,
            sink,
            seq: 0,
        }
    }

    /// 发一个事件，自动带帧信息与递增序号。
    pub fn emit(&mut self, event: Event) {
        self.seq += 1;
        let frame = Frame::new(self.run_id, self.seq, self.lane, event);
        self.sink.emit(frame.event);
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }
}

#[async_trait]
pub trait Middleware: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;

    /// 回合开始，模型调用之前。适合装配提示词、注入上下文。
    async fn before_turn(&self, _ctx: &mut TurnCtx<'_>) -> Flow {
        Flow::Continue
    }

    /// 每次调模型之前。可以改写请求（裁剪消息、注入工具）。
    async fn before_model(&self, _ctx: &mut TurnCtx<'_>, _request: &mut ModelRequest) -> Flow {
        Flow::Continue
    }

    /// 模型返回之后、跑工具之前。审批类中间件在这里中断。
    async fn after_model(&self, _ctx: &mut TurnCtx<'_>, _response: &mut ModelResponse) -> Flow {
        Flow::Continue
    }

    /// 每个工具调用之后。适合大结果逐出、结果落库。
    async fn after_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        _call_id: &str,
        _output: &ToolOutput,
    ) -> Flow {
        Flow::Continue
    }

    /// 回合结束（正常或中断）。适合压缩、计费、写 outbox。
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
            if !flow.is_continue() {
                return flow;
            }
        }
        Flow::Continue
    }

    pub async fn before_model(&self, ctx: &mut TurnCtx<'_>, request: &mut ModelRequest) -> Flow {
        for middleware in &self.items {
            let flow = middleware.before_model(ctx, request).await;
            if !flow.is_continue() {
                return flow;
            }
        }
        Flow::Continue
    }

    pub async fn after_model(&self, ctx: &mut TurnCtx<'_>, response: &mut ModelResponse) -> Flow {
        for middleware in &self.items {
            let flow = middleware.after_model(ctx, response).await;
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
        output: &ToolOutput,
    ) -> Flow {
        for middleware in &self.items {
            let flow = middleware.after_tool(ctx, call_id, output).await;
            if !flow.is_continue() {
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

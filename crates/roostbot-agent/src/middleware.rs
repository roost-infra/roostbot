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
    sink: &'a dyn AgentSink,
    seq: u64,
}

impl<'a> TurnCtx<'a> {
    #[must_use]
    pub const fn new(scope: AgentScope, messages: Vec<Message>, sink: &'a dyn AgentSink) -> Self {
        Self {
            scope,
            step: 0,
            messages,
            sink,
            seq: 0,
        }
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

    async fn after_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        _call_id: &str,
        _output: &ToolOutput,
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

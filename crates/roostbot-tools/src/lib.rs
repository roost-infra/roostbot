//! 工具实现。
//!
//! 与循环分离的理由（对齐 Codex 的 `codex-rs/tools` 与
//! `core/src/tools/handlers/`）：循环只负责调度，工具是产品能力，
//! 增减工具不应该触碰调度代码。
//!
//! 目前只有多 agent 协作的四个工具，见 `subagent`。

pub mod plan;
pub mod subagent;

pub use plan::{PlanState, UpdatePlan};
pub use subagent::{CloseAgent, SendMessage, SpawnAgent, WaitAgent, subagent_tools};

use std::sync::Arc;

use roostbot_agent::ToolRegistry;

/// 把多 agent 协作工具注册进一个 registry。
#[must_use]
pub fn with_subagent_tools(
    mut registry: ToolRegistry,
    hub: Arc<roostbot_agent::SubAgentHub>,
) -> ToolRegistry {
    for tool in subagent_tools(hub) {
        registry.register(tool);
    }
    registry
}

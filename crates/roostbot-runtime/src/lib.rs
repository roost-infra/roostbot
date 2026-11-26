//! Agent 运行时与计算提供者（骨架）。
//!
//! 对齐 `roost-cloud` 的四层模型（`docs/design/runtime-providers.md`）：
//!
//! ```text
//! Layer 1  Control Plane          房间/回合/SSE/事件/token —— 本 crate 不碰
//! Layer 2  WorkspaceRuntimeManager 编排：签 token → 建 RuntimeSpec → ready → 落库
//! Layer 3  RuntimeProvider         计算与生命周期：docker / daytona / kubernetes / local
//! Layer 4  AgentAdapter            容器里的 harness：dsh / claude-code / codex / grok-build
//! ```
//!
//! 两条轴**正交**：同一个 workspace 可以在任一 Provider 上跑，里面装任一 Adapter。
//! 这解释了"workspace/sandbox 跟谁对齐"——**资源模型跟 dsalpha，执行边界跟这套四层**。
//!
//! 本 crate 只放 Layer 3/4 的**契约**。实现（ACP 客户端、Docker 调用）不在这一阶段。

pub mod adapter;
pub mod provider;

pub use adapter::{
    AgentAdapter, AgentCapabilities, AgentProbe, AgentRuntimeError, AgentRuntimeKind, AgentSession,
    AgentSessionSpec, AgentTurn, CancelReason, PromptOutcome, RuntimeDescriptor, RuntimeProtocol,
    builtin_descriptors, default_capabilities,
};
pub use provider::{RuntimeKey, RuntimePhase, RuntimeProvider, RuntimeProviderId, RuntimeSpec};

//! 自研 agent 循环。
//!
//! 设计取舍（见 `docs/adr/0002-own-agent-loop.md`）：
//! - **不移植任何图框架**。循环只有 "调模型 → 跑工具 → 再调模型"，状态是显式的 `Vec<Message>`；
//! - 中间件只有 6 个钩子，按顺序执行；钩子返回 `Flow` 决定继续 / 停止 / 中断 / 挂起；
//! - 事件通过 `EventSink` 发出，与传输层（SSE / WebSocket）解耦。

pub mod approval;
pub mod builtin;
pub mod cancel;
pub mod compression;
pub mod engine;
pub mod event;
pub mod hygiene;
pub mod image_capture;
pub mod inbox;
pub mod message;
pub mod middleware;
pub mod model;
pub mod model_mode;
pub mod plan;
pub mod prefix_diag;
pub mod provenance;
pub mod sink;
pub mod skills_read;
pub mod subagent;
pub mod tool;
pub mod tool_pack;
pub mod verify;

pub use approval::{
    ApprovalBroker, ApprovalDecision, ApprovalError, ApprovalId, ApprovalRequest, DenyAllBroker,
};
pub use cancel::{CancelFlag, CancelReason, Cancellation, NeverCancel};
pub use compression::{CompactionStrategy, CompressionReport, ContextCompression, NoCompression};
pub use engine::{CompletedCall, Engine, EngineError, EngineOutcome, ResumeCall};
pub use event::{
    AgentEvent, AgentEventRecord, AgentScope, AgentStatus, ProvenanceRecord, ToolOutcome,
};
pub use hygiene::{
    LARGE_RESULT_BYTES, LargeResultEvictor, REPEAT_CALL_REFUSED, REPEAT_LIMIT, RepeatCallGuard,
    SpilledResult,
};
pub use image_capture::{ImageBudget, ImageCapture};
pub use message::{Message, Role, SUMMARY_PREFIX, ToolCall, summary_message};
pub use middleware::{Flow, Middleware, MiddlewareChain, TurnCtx};
pub use model::{
    Model, ModelError, ModelRequest, ModelResponse, PieceSink, RetryReason, ScriptedModel,
    StreamPiece, Usage,
};
pub use model_mode::{MODEL_MODE_ENV, ModelMode};
pub use sink::{AgentSink, FanoutSink, MemorySink, NullSink};
pub use skills_read::{
    READ_FILE_TOOL, SkillLoadedRecorder, SkillToolGate, SkillsReadMiddleware,
    skill_name_from_read_path,
};
pub use subagent::{
    ParentScope, SubAgentDirective, SubAgentError, SubAgentHandle, SubAgentHub, SubAgentSpawner,
    SubAgentSpec, WaitOutcome,
};
pub use tool::{Tool, ToolError, ToolOutput, ToolRegistry, ToolSpec, ToolSurface};
pub use tool_pack::{Capabilities, ToolBuildCtx, ToolPack, ToolSink};
pub use verify::{
    CheckReport, EDIT_TOOL_NAMES, ScopedCheckRunner, VerifyConfig, VerifyMiddleware,
    crate_for_path, edited_paths,
};

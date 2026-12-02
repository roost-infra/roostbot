//! Workflow：可执行、确定性的多子 agent 编排（issue #180）。
//!
//! 设计见 `docs/design/workflow.md`。第一版 **native-first**：
//! 定义是 JSON DAG（agent / map / pipeline / parallel / pass），不是 JS 脚本；
//! 引擎只负责拓扑调度、模板插值、并发与失败策略，真正的子 agent
//! 由宿主（[`engine::WorkflowHost`]）执行——生产实现复用现有 subagent hub。
//!
//! 分层：
//! - [`definition`]：线上/落库的 JSON 形状；
//! - [`validation`]：保存前与 run 前的同一套校验；
//! - [`template`]：`{{params.x}}` / `{{steps.id}}` / `{{item}}` 简单插值；
//! - [`engine`]：DAG 执行、并发上限、dispatch 上限、超时/取消；
//! - [`catalog`]：给 agent 工具与 API 用的存储/运行接口；
//! - [`builtin`]：随二进制发布的内置 workflow。

pub mod builtin;
pub mod catalog;
pub mod definition;
pub mod engine;
pub mod error;
pub mod template;
pub mod validation;

pub use builtin::{BUILTIN_WORKFLOWS, builtin_definition, builtin_names, find_builtin};
pub use catalog::{
    CreateWorkflowInput, RunCreated, RunRequest, UpdateWorkflowInput, WorkflowCatalog,
    WorkflowSummary,
};
pub use definition::{
    AgentStep, DEFAULT_MAX_CONCURRENCY, DEFAULT_RUN_TIMEOUT_S, DEFAULT_STEP_TIMEOUT_S,
    EngineLimits, Limits, MAX_DEFINITION_BYTES, MAX_DISPATCHES_PER_RUN, MAX_OUTPUT_BYTES,
    MAX_STEPS_PER_RUN, OutputFormat, StepAction, StepSpec, WorkflowDefinition,
};
pub use engine::{
    AgentRequest, CancelToken, ExecutionOutcome, HostError, NoopObserver, WorkflowEvent,
    WorkflowHost, WorkflowObserver, execute,
};
pub use error::WorkflowError;
pub use validation::{validate, validate_name, validate_params};

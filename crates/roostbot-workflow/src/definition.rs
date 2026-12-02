//! Workflow 定义（线上 / 落库的 JSON 形状）。
//!
//! 形状对齐 `docs/design/workflow.md` §4。刻意只支持五种步骤：
//! `agent` / `map` / `parallel` / `pipeline` / `pass`。定义是**数据**，没有 eval。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 单份定义的大小上限（保存前校验）。
pub const MAX_DEFINITION_BYTES: usize = 256 * 1024;
/// 单次 run 的步骤上限。
pub const MAX_STEPS_PER_RUN: usize = 50;
/// 单次 run 的 agent dispatch 上限。
pub const MAX_DISPATCHES_PER_RUN: usize = 20;
/// 并发默认值。
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;
/// 单个步骤的默认超时（秒）。
pub const DEFAULT_STEP_TIMEOUT_S: u64 = 300;
/// 整次 run 的默认超时（秒）。
pub const DEFAULT_RUN_TIMEOUT_S: u64 = 1800;
/// 单个步骤输出的默认上限（字节）。
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;

fn default_version() -> u32 {
    1
}

/// 一份 workflow 定义。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    /// 定义版本号（定义自身演进用，不参与调度）。
    #[serde(default = "default_version")]
    pub version: u32,
    /// 可选名字。`PUT /workflows/{name}` 以路径为准；这里允许与路径同名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// run 入参的 JSON Schema（可选）。
    #[serde(
        default,
        rename = "params_schema",
        skip_serializing_if = "Option::is_none"
    )]
    pub params_schema: Option<Value>,
    /// 失败策略：默认 `false` = 单步失败不拖垮整次 run（失败步骤输出 `null`）。
    #[serde(default)]
    pub fail_fast: bool,
    /// 覆盖默认并发。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    /// 覆盖默认限额。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    #[serde(default)]
    pub steps: Vec<StepSpec>,
}

impl WorkflowDefinition {
    /// 从任意 JSON 解析（工具 / API 的入口）。
    ///
    /// # Errors
    /// JSON 形状不匹配。
    pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }

    /// 解析后的有效限额（定义覆盖 > 默认值）。
    #[must_use]
    pub fn engine_limits(&self) -> EngineLimits {
        let base = EngineLimits::default();
        let limits = self.limits.as_ref();
        EngineLimits {
            max_steps: limits
                .and_then(|limits| limits.max_steps)
                .unwrap_or(base.max_steps),
            max_dispatches: limits
                .and_then(|limits| limits.max_dispatches)
                .unwrap_or(base.max_dispatches),
            max_concurrency: self
                .max_concurrency
                .or_else(|| limits.and_then(|limits| limits.max_concurrency))
                .unwrap_or(base.max_concurrency),
            step_timeout_s: limits
                .and_then(|limits| limits.step_timeout_s)
                .unwrap_or(base.step_timeout_s),
            run_timeout_s: limits
                .and_then(|limits| limits.run_timeout_s)
                .unwrap_or(base.run_timeout_s),
            max_output_bytes: limits
                .and_then(|limits| limits.max_output_bytes)
                .unwrap_or(base.max_output_bytes),
        }
    }
}

/// 定义里可覆盖的限额。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dispatches: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_timeout_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
}

/// 解析后的限额（全部有值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineLimits {
    pub max_steps: usize,
    pub max_dispatches: usize,
    pub max_concurrency: usize,
    pub step_timeout_s: u64,
    pub run_timeout_s: u64,
    pub max_output_bytes: usize,
}

impl Default for EngineLimits {
    fn default() -> Self {
        Self {
            max_steps: MAX_STEPS_PER_RUN,
            max_dispatches: MAX_DISPATCHES_PER_RUN,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            step_timeout_s: DEFAULT_STEP_TIMEOUT_S,
            run_timeout_s: DEFAULT_RUN_TIMEOUT_S,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }
}

/// 一个步骤：公共元数据 + 具体动作。
///
/// `#[serde(flatten)]` 让线上形状是
/// `{"id": "news", "type": "agent", "prompt": "..."}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepSpec {
    /// 顶层步骤必填；map / parallel 的内层步骤可省略。
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(flatten)]
    pub action: StepAction,
}

impl StepSpec {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        self.action.kind()
    }
}

/// 步骤动作（JSON 的 `type` 字段）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StepAction {
    /// 派一个子 agent。
    Agent(AgentStep),
    /// 对数组每一项跑同一个子步骤。
    Map {
        /// 取值表达式，例如 `params.symbols`。
        over: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrency: Option<usize>,
        step: Box<StepSpec>,
    },
    /// 显式并发的多个子步骤。
    Parallel { steps: Vec<StepSpec> },
    /// 对数组每一项**按顺序**跑多个阶段；每项独立，无阶段屏障。
    ///
    /// 对应 dsalpa 的 `pipeline(items, ...stages)`：item A 可以在 stage 2，
    /// 而 item B 还在 stage 1，整次 run 的成本是最慢的一条链。
    Pipeline {
        /// 取值表达式，例如 `params.tickers`。
        over: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrency: Option<usize>,
        stages: Vec<StepSpec>,
    },
    /// 常量 / 参数映射占位。
    Pass {
        #[serde(default)]
        value: Value,
    },
}

impl StepAction {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Agent(_) => "agent",
            Self::Map { .. } => "map",
            Self::Parallel { .. } => "parallel",
            Self::Pipeline { .. } => "pipeline",
            Self::Pass { .. } => "pass",
        }
    }
}

/// `agent` 动作。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStep {
    /// 角色名；省略 = 部署默认角色。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    /// 提示词模板（支持 `{{params.x}}` / `{{steps.id}}` / `{{item}}`）。
    pub prompt: String,
    /// 输出解释方式：`text`（默认）或 `json`。
    #[serde(default)]
    pub output: OutputFormat,
    /// 这一步是**必需**的：失败或输出 `null` 时整次 run 失败，即使
    /// `fail_fast = false` 也不把失败步骤静默置 null（issue #309）。
    #[serde(default)]
    pub required: bool,
    /// 输出 JSON Schema（可选）。校验失败按步骤失败处理（issue #309）；
    /// 与 `output = "json"` 配合时先解析、再校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
}

/// agent 输出格式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// 原始文本，包成 JSON string。
    #[default]
    Text,
    /// 要求 / 解析为 JSON；解析失败时步骤失败。
    Json,
}

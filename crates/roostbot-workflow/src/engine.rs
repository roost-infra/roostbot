//! 原生 DAG 执行引擎（`docs/design/workflow.md` §5）。
//!
//! 引擎只认识 [`WorkflowHost`]：生产实现把 `agent` 步骤接到现有
//! subagent hub，测试用 fake host。调度语义：
//!
//! - 按 `depends_on` 分层（同一批可并行，受 `max_concurrency`）；
//! - `map` 每项独立执行、保留输入顺序、单项失败输出 `null`（默认）；
//! - 全局 dispatch 计数（`max_dispatches`），超限的 slot 为 `null`；
//! - 单步超时 / 整次 run 超时 / 协作式取消；
//! - `fail_fast` 时第一个失败终止整次 run。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::definition::{EngineLimits, OutputFormat, StepAction, StepSpec, WorkflowDefinition};
use crate::error::WorkflowError;
use crate::template::{TemplateContext, render, render_value};
use crate::validation::validate;

/// 协作式取消令牌。宿主在等待子 agent 时应把它交给 `select!`。
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// 一个 agent 步骤的宿主请求。
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub step_id: String,
    pub prompt: String,
    pub subagent: Option<String>,
    pub output: OutputFormat,
    /// 输出 JSON Schema；`None` = 不校验（issue #309）。
    pub schema: Option<Value>,
    pub timeout: Duration,
    pub cancel: CancelToken,
}

/// 真正执行子 agent 的宿主。
#[async_trait]
pub trait WorkflowHost: Send + Sync {
    async fn run_agent(&self, request: AgentRequest) -> Result<Value, HostError>;
}

/// 宿主失败。`Cancelled` / `Timeout` 会向上传递并终止整次 run。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    #[error("{0}")]
    Failed(String),
    #[error("子 agent 已取消")]
    Cancelled,
    #[error("子 agent 超时")]
    Timeout,
}

/// 进度事件。由宿主（worker）落 step 表 / 发 SSE 帧。
#[derive(Debug, Clone)]
pub enum WorkflowEvent {
    StepStarted {
        step_id: String,
        kind: String,
        label: Option<String>,
    },
    StepDone {
        step_id: String,
        status: &'static str,
        duration_ms: u64,
        output: Value,
        error: Option<String>,
    },
    Log {
        message: String,
    },
}

/// 进度观察者。默认实现什么都不做。
#[async_trait]
pub trait WorkflowObserver: Send + Sync {
    async fn event(&self, event: WorkflowEvent);
}

/// 空观察者。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopObserver;

#[async_trait]
impl WorkflowObserver for NoopObserver {
    async fn event(&self, _event: WorkflowEvent) {}
}

/// 执行结果：每个顶层步骤的输出（失败/超预算的步骤为 `null`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionOutcome {
    pub outputs: BTreeMap<String, Value>,
}

/// 执行一份已经解析的定义。
///
/// # Errors
/// 定义非法、整次超时、取消、`fail_fast` 下的步骤失败。
pub async fn execute(
    definition: &WorkflowDefinition,
    params: &Value,
    host: &dyn WorkflowHost,
    observer: &dyn WorkflowObserver,
    cancel: &CancelToken,
) -> Result<ExecutionOutcome, WorkflowError> {
    validate(definition)?;
    let limits = definition.engine_limits();
    if definition.steps.len() > limits.max_steps {
        return Err(WorkflowError::validation(
            "too_many_steps",
            format!(
                "步骤数 {} 超过本次 run 的上限 {}",
                definition.steps.len(),
                limits.max_steps
            ),
        ));
    }
    if limits.max_concurrency == 0 {
        return Err(WorkflowError::validation(
            "invalid_step",
            "max_concurrency 必须大于 0",
        ));
    }
    let run = RunState {
        host,
        observer,
        cancel,
        limits,
        fail_fast: definition.fail_fast,
        dispatches: AtomicUsize::new(0),
        params,
    };
    let duration = Duration::from_secs(limits.run_timeout_s.max(1));
    match tokio::time::timeout(duration, run.execute_dag(&definition.steps)).await {
        Ok(result) => result,
        Err(_) => Err(WorkflowError::Timeout),
    }
}

struct RunState<'a> {
    host: &'a dyn WorkflowHost,
    observer: &'a dyn WorkflowObserver,
    cancel: &'a CancelToken,
    limits: EngineLimits,
    fail_fast: bool,
    dispatches: AtomicUsize,
    params: &'a Value,
}

impl RunState<'_> {
    async fn execute_dag(&self, steps: &[StepSpec]) -> Result<ExecutionOutcome, WorkflowError> {
        let mut outputs: BTreeMap<String, Value> = BTreeMap::new();
        let mut remaining: BTreeSet<&str> = steps.iter().map(|step| step.id.as_str()).collect();
        let concurrency = self.limits.max_concurrency.max(1);
        let semaphore = Arc::new(Semaphore::new(concurrency));

        while !remaining.is_empty() {
            self.check_cancel_or_timeout()?;
            let ready: Vec<&StepSpec> = steps
                .iter()
                .filter(|step| {
                    remaining.contains(step.id.as_str())
                        && step
                            .depends_on
                            .iter()
                            .all(|dependency| outputs.contains_key(dependency))
                })
                .collect();
            if ready.is_empty() {
                return Err(WorkflowError::validation(
                    "cycle",
                    "依赖无法满足（存在环或未知依赖）",
                ));
            }

            let context = TemplateContext::new(self.params, &outputs);
            let futures = ready.iter().map(|step| {
                let permit = semaphore.clone();
                async move {
                    let _permit = permit
                        .acquire()
                        .await
                        .map_err(|_| WorkflowError::Internal("并发信号量已关闭".to_owned()))?;
                    self.run_step(step, &context).await
                }
            });
            let results = futures_util::future::join_all(futures).await;
            for (step, result) in ready.iter().zip(results) {
                remaining.remove(step.id.as_str());
                match result {
                    Ok(output) => {
                        outputs.insert(step.id.clone(), output);
                    }
                    Err(err) if Self::abort_on(&err) => return Err(err),
                    Err(err) if self.fail_fast => {
                        return Err(WorkflowError::StepFailed {
                            step: step.id.clone(),
                            message: err.to_string(),
                        });
                    }
                    Err(err) => {
                        self.log(&format!("步骤 {} 失败，输出置 null: {err}", step.id))
                            .await;
                        outputs.insert(step.id.clone(), Value::Null);
                    }
                }
            }
        }
        Ok(ExecutionOutcome { outputs })
    }

    fn abort_on(err: &WorkflowError) -> bool {
        matches!(
            err,
            WorkflowError::Cancelled
                | WorkflowError::Timeout
                | WorkflowError::Internal(_)
                // `required` 步骤失败是 run 级失败：continue 语义不能把它吞成 null。
                | WorkflowError::RequiredStepFailed { .. }
        )
    }

    fn check_cancel_or_timeout(&self) -> Result<(), WorkflowError> {
        if self.cancel.is_cancelled() {
            return Err(WorkflowError::Cancelled);
        }
        Ok(())
    }

    async fn run_step(
        &self,
        step: &StepSpec,
        context: &TemplateContext<'_>,
    ) -> Result<Value, WorkflowError> {
        let started = Instant::now();
        self.observer
            .event(WorkflowEvent::StepStarted {
                step_id: step.id.clone(),
                kind: step.kind().to_owned(),
                label: step.label.clone(),
            })
            .await;
        let result = self.run_action(&step.action, context, &step.id).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &result {
            Ok(output) => {
                self.observer
                    .event(WorkflowEvent::StepDone {
                        step_id: step.id.clone(),
                        status: "completed",
                        duration_ms,
                        output: output.clone(),
                        error: None,
                    })
                    .await;
            }
            Err(err) => {
                self.observer
                    .event(WorkflowEvent::StepDone {
                        step_id: step.id.clone(),
                        status: "failed",
                        duration_ms,
                        output: Value::Null,
                        error: Some(err.to_string()),
                    })
                    .await;
            }
        }
        result
    }

    async fn run_action(
        &self,
        action: &StepAction,
        context: &TemplateContext<'_>,
        step_id: &str,
    ) -> Result<Value, WorkflowError> {
        self.check_cancel_or_timeout()?;
        match action {
            StepAction::Agent(agent) => {
                let prompt = render(&agent.prompt, context)?;
                let prompt = prompt
                    .as_str()
                    .map_or_else(|| prompt.to_string(), str::to_owned);
                self.run_agent(
                    step_id.to_owned(),
                    prompt,
                    agent.subagent.clone(),
                    agent.output,
                    agent.required,
                    agent.schema.clone(),
                )
                .await
            }
            StepAction::Pass { value } => render_value(value, context),
            StepAction::Map {
                over,
                max_concurrency,
                step,
            } => {
                // `over` 是**表达式**（`params.symbols`），不是带 `{{}}` 的模板；
                // 也接受显式模板写法，两种都落到同一套查表。
                let expression = if over.contains("{{") {
                    over.clone()
                } else {
                    format!("{{{{{over}}}}}")
                };
                let over = render(&expression, context)?;
                let Value::Array(items) = over else {
                    return Err(WorkflowError::validation(
                        "invalid_step",
                        format!("map.over 必须解析为数组（{step_id}）"),
                    ));
                };
                let concurrency = max_concurrency
                    .unwrap_or(self.limits.max_concurrency)
                    .clamp(1, 32);
                self.run_map(&items, &step.action, context, step_id, concurrency)
                    .await
            }
            StepAction::Parallel { steps } => self.run_parallel(steps, context, step_id).await,
            StepAction::Pipeline {
                over,
                max_concurrency,
                stages,
            } => {
                let expression = if over.contains("{{") {
                    over.clone()
                } else {
                    format!("{{{{{over}}}}}")
                };
                let over = render(&expression, context)?;
                let Value::Array(items) = over else {
                    return Err(WorkflowError::validation(
                        "invalid_step",
                        format!("pipeline.over 必须解析为数组（{step_id}）"),
                    ));
                };
                let concurrency = max_concurrency
                    .unwrap_or(self.limits.max_concurrency)
                    .clamp(1, 32);
                self.run_pipeline(&items, stages, context, step_id, concurrency)
                    .await
            }
        }
    }

    async fn run_map(
        &self,
        items: &[Value],
        action: &StepAction,
        context: &TemplateContext<'_>,
        step_id: &str,
        concurrency: usize,
    ) -> Result<Value, WorkflowError> {
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let futures = items.iter().enumerate().map(|(index, item)| {
            let permit = semaphore.clone();
            let child_id = format!("{step_id}.{index}");
            async move {
                let _permit = permit
                    .acquire()
                    .await
                    .map_err(|_| WorkflowError::Internal("map 信号量已关闭".to_owned()))?;
                if self.cancel.is_cancelled() {
                    return Err(WorkflowError::Cancelled);
                }
                // dispatch 预算在叶子 agent（`run_agent`）里扣；这里不再预扣，
                // 否则一层 map 会把预算用两遍。非 agent 的子步骤不占 dispatch。
                let item_context = context.with_item(item, index);
                Box::pin(self.run_action(action, &item_context, &child_id)).await
            }
        });
        let results = futures_util::future::join_all(futures).await;
        let mut values = Vec::with_capacity(results.len());
        for result in results {
            match result {
                Ok(value) => values.push(value),
                Err(err) if Self::abort_on(&err) => return Err(err),
                Err(err) if self.fail_fast => return Err(err),
                Err(err) => {
                    self.log(&format!("map 单项失败，slot 置 null: {err}"))
                        .await;
                    values.push(Value::Null);
                }
            }
        }
        Ok(Value::Array(values))
    }

    async fn run_pipeline(
        &self,
        items: &[Value],
        stages: &[StepSpec],
        context: &TemplateContext<'_>,
        step_id: &str,
        concurrency: usize,
    ) -> Result<Value, WorkflowError> {
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let futures = items.iter().enumerate().map(|(index, item)| {
            let permit = semaphore.clone();
            async move {
                let permit = permit
                    .acquire()
                    .await
                    .map_err(|_| WorkflowError::Internal("pipeline 信号量已关闭".to_owned()))?;
                if self.cancel.is_cancelled() {
                    return Err(WorkflowError::Cancelled);
                }
                let _permit = permit;
                let mut prev = Value::Null;
                for (stage_index, stage) in stages.iter().enumerate() {
                    if self.cancel.is_cancelled() {
                        return Err(WorkflowError::Cancelled);
                    }
                    let stage_context = context.with_item(item, index).with_prev(&prev);
                    let child_id = format!("{step_id}.{index}.{stage_index}");
                    match self
                        .run_action(&stage.action, &stage_context, &child_id)
                        .await
                    {
                        Ok(value) => prev = value,
                        Err(err) if Self::abort_on(&err) => return Err(err),
                        // dsalpa: a throwing/empty stage nulls the item and
                        // skips its remaining stages; fail_fast still aborts.
                        Err(err) if self.fail_fast => return Err(err),
                        Err(err) => {
                            self.log(&format!(
                                "pipeline 条目 {index} 的 stage {stage_index} 失败，置 null: {err}"
                            ))
                            .await;
                            return Ok(Value::Null);
                        }
                    }
                }
                Ok(prev)
            }
        });
        let results = futures_util::future::join_all(futures).await;
        let mut values = Vec::with_capacity(results.len());
        for result in results {
            match result {
                Ok(value) => values.push(value),
                Err(err) if Self::abort_on(&err) => return Err(err),
                Err(err) if self.fail_fast => return Err(err),
                Err(err) => {
                    self.log(&format!("pipeline 单项失败，slot 置 null: {err}"))
                        .await;
                    values.push(Value::Null);
                }
            }
        }
        Ok(Value::Array(values))
    }

    async fn run_parallel(
        &self,
        steps: &[StepSpec],
        context: &TemplateContext<'_>,
        step_id: &str,
    ) -> Result<Value, WorkflowError> {
        let semaphore = Arc::new(Semaphore::new(self.limits.max_concurrency.max(1)));
        let futures = steps.iter().enumerate().map(|(index, step)| {
            let permit = semaphore.clone();
            let key = if step.id.is_empty() {
                format!("{step_id}.{index}")
            } else {
                step.id.clone()
            };
            async move {
                let Ok(_permit) = permit.acquire().await else {
                    return (
                        key,
                        Err(WorkflowError::Internal("parallel 信号量已关闭".to_owned())),
                    );
                };
                if self.cancel.is_cancelled() {
                    return (key, Err(WorkflowError::Cancelled));
                }
                let result = Box::pin(self.run_action(&step.action, context, &key)).await;
                (key, result)
            }
        });
        let results = futures_util::future::join_all(futures).await;
        let mut object = serde_json::Map::new();
        for (key, result) in results {
            match result {
                Ok(value) => {
                    object.insert(key, value);
                }
                Err(err) if Self::abort_on(&err) => return Err(err),
                Err(err) if self.fail_fast => {
                    return Err(WorkflowError::StepFailed {
                        step: key,
                        message: err.to_string(),
                    });
                }
                Err(err) => {
                    self.log(&format!("parallel 子步骤 {key} 失败，置 null: {err}"))
                        .await;
                    object.insert(key, Value::Null);
                }
            }
        }
        Ok(Value::Object(object))
    }

    #[allow(clippy::too_many_arguments)] // step 的五件事（id/prompt/role/格式/契约）本就是一个整体。
    async fn run_agent(
        &self,
        step_id: String,
        prompt: String,
        subagent: Option<String>,
        output: OutputFormat,
        required: bool,
        schema: Option<Value>,
    ) -> Result<Value, WorkflowError> {
        if !self.take_dispatch() {
            return Err(WorkflowError::DispatchLimit {
                limit: self.limits.max_dispatches,
            });
        }
        // JSON 输出必须写成硬约束：只靠调用方 prompt 里的"输出 JSON"在
        // 子代理没有数据/工具时会退化成解释性文字（#327）。
        let schema_note = schema.as_ref().map_or_else(String::new, |schema| {
            format!("\n输出必须匹配这个 JSON Schema：{schema}")
        });
        let prompt = if output == OutputFormat::Json {
            format!(
                "{prompt}\n\n只返回一个合法 JSON 对象或数组；不要 markdown 代码围栏，不要解释，不要前后缀。{schema_note}"
            )
        } else {
            prompt
        };
        let make_request = |prompt: String| AgentRequest {
            step_id: step_id.clone(),
            prompt,
            subagent: subagent.clone(),
            output,
            schema: schema.clone(),
            timeout: Duration::from_secs(self.limits.step_timeout_s.max(1)),
            cancel: self.cancel.clone(),
        };
        let request = make_request(prompt.clone());
        // `required` 步骤的任何失败都要把 run 一起带下去；非必需步骤沿用
        // `fail_fast` / continue 语义。两条收口路径共用同一个构造器。
        let fail = |message: String| {
            if required {
                WorkflowError::RequiredStepFailed {
                    step: step_id.clone(),
                    message,
                }
            } else {
                WorkflowError::StepFailed {
                    step: step_id.clone(),
                    message,
                }
            }
        };
        let result = tokio::time::timeout(
            Duration::from_secs(self.limits.step_timeout_s.max(1)),
            self.host.run_agent(request),
        )
        .await;
        let value = match result {
            Ok(Ok(value)) => value,
            Ok(Err(HostError::Cancelled)) => return Err(WorkflowError::Cancelled),
            Ok(Err(HostError::Timeout)) => return Err(fail("子 agent 超时".to_owned())),
            Ok(Err(HostError::Failed(message))) => return Err(fail(message)),
            Err(_) => return Err(fail("步骤超时".to_owned())),
        };
        let normalize = |value: Value| -> Result<Value, String> {
            let value = interpret_output(value, output)?;
            if let Some(schema) = &schema {
                validate_output(schema, &value)?;
            }
            Ok(value)
        };
        let value = match normalize(value) {
            Ok(value) => value,
            Err(first) if output == OutputFormat::Json => {
                // 解析/schema 失败重试一次；把错误原文回给子代理，避免它继续猜格式。
                let retry_prompt = format!(
                    "{prompt}\n\n上一次输出不符合要求：{first}。请按上面的 JSON Schema 只返回合法 JSON。"
                );
                let retry = tokio::time::timeout(
                    Duration::from_secs(self.limits.step_timeout_s.max(1)),
                    self.host.run_agent(make_request(retry_prompt)),
                )
                .await;
                let retry_value = match retry {
                    Ok(Ok(value)) => value,
                    Ok(Err(HostError::Cancelled)) => return Err(WorkflowError::Cancelled),
                    Ok(Err(HostError::Timeout)) => {
                        return Err(fail("子 agent 重试超时".to_owned()));
                    }
                    Ok(Err(HostError::Failed(message))) => return Err(fail(message)),
                    Err(_) => return Err(fail("重试超时".to_owned())),
                };
                normalize(retry_value)
                    .map_err(|second| fail(format!("{first}；重试后仍失败：{second}")))?
            }
            Err(err) => return Err(fail(err)),
        };
        if value.is_null() {
            // `null` 输出在 continue 模式下会被下游当成"有结果但内容为空"；
            // 必需步骤必须显式失败（issue #309）。
            return Err(fail("步骤输出为 null".to_owned()));
        }
        Ok(enforce_output_limit(value, self.limits.max_output_bytes))
    }

    fn take_dispatch(&self) -> bool {
        let max = self.limits.max_dispatches;
        let mut current = self.dispatches.load(Ordering::SeqCst);
        loop {
            if current >= max {
                return false;
            }
            match self.dispatches.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    async fn log(&self, message: &str) {
        self.observer
            .event(WorkflowEvent::Log {
                message: message.to_owned(),
            })
            .await;
    }
}

fn interpret_output(value: Value, output: OutputFormat) -> Result<Value, String> {
    match output {
        OutputFormat::Text => Ok(value),
        OutputFormat::Json => match value {
            Value::String(text) => {
                let text = strip_code_fence(text.trim());
                serde_json::from_str(text).map_err(|err| format!("输出不是合法 JSON: {err}"))
            }
            other => Ok(other),
        },
    }
}

/// 按步骤的 `schema` 校验输出（issue #309）。
///
/// 与 `params_schema` 共用 `jsonschema`：定义保存时已校验过 schema 本身，
/// 这里仍重新构造一次 validator，避免把"校验器"塞进可克隆的执行状态。
fn validate_output(schema: &Value, output: &Value) -> Result<(), String> {
    let validator =
        jsonschema::validator_for(schema).map_err(|err| format!("步骤 schema 非法: {err}"))?;
    validator
        .validate(output)
        .map_err(|err| format!("输出不符合 schema: {err}"))
}

fn strip_code_fence(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    let rest = rest.strip_prefix("json").unwrap_or(rest);
    let rest = rest.trim_start();
    rest.strip_suffix("```").map_or(text, str::trim)
}

fn enforce_output_limit(value: Value, max_bytes: usize) -> Value {
    let encoded = value.to_string();
    if encoded.len() <= max_bytes {
        return value;
    }
    let mut truncated: String = encoded.chars().take(max_bytes).collect();
    truncated.push_str("…[truncated]");
    Value::String(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::WorkflowDefinition;
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;

    #[derive(Debug, Default)]
    struct FakeHost {
        calls: AtomicU32,
        active: AtomicU32,
        peak: AtomicU32,
        prompts: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl WorkflowHost for FakeHost {
        async fn run_agent(&self, request: AgentRequest) -> Result<Value, HostError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            self.prompts
                .lock()
                .expect("锁未毒化")
                .push(request.prompt.clone());
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if request.prompt.contains("FAIL") {
                return Err(HostError::Failed("boom".to_owned()));
            }
            if request.prompt.contains("NULL") {
                return Ok(Value::Null);
            }
            if request.prompt.contains("BADJSON") {
                if request.prompt.contains("上一次输出不符合要求") {
                    return Ok(json!("{\"ok\":true}"));
                }
                return Ok(json!("先解释一下，然后没有 JSON"));
            }
            if request.prompt.contains("JSON") {
                return Ok(json!("{\"ok\":true}"));
            }
            Ok(json!(request.prompt))
        }
    }

    fn definition(value: Value) -> WorkflowDefinition {
        serde_json::from_value(value).expect("定义可解析")
    }

    #[tokio::test]
    async fn map_preserves_order_and_honours_concurrency() {
        let host = FakeHost::default();
        let def = definition(json!({
            "max_concurrency": 2,
            "steps": [{
                "id": "fan", "type": "map", "over": "params.items", "max_concurrency": 2,
                "step": {"type": "agent", "prompt": "item={{item}}"}
            }]
        }));
        let params = json!({"items": [1, 2, 3, 4, 5, 6]});
        let outcome = execute(&def, &params, &host, &NoopObserver, &CancelToken::new())
            .await
            .expect("run 成功");
        assert_eq!(
            outcome.outputs["fan"],
            json!(["item=1", "item=2", "item=3", "item=4", "item=5", "item=6"])
        );
        assert!(host.peak.load(Ordering::SeqCst) <= 2);
    }

    #[tokio::test]
    async fn pipeline_runs_stages_per_item_with_prev_and_no_barrier() {
        let host = FakeHost::default();
        let def = definition(json!({
            "max_concurrency": 2,
            "steps": [{
                "id": "review", "type": "pipeline", "over": "params.items", "max_concurrency": 2,
                "stages": [
                    {"type": "agent", "prompt": "read {{item}}"},
                    {"type": "agent", "prompt": "challenge {{prev}} for {{item}}"}
                ]
            }]
        }));
        let params = json!({"items": ["a", "b", "c"]});
        let outcome = execute(&def, &params, &host, &NoopObserver, &CancelToken::new())
            .await
            .expect("pipeline 成功");
        assert_eq!(
            outcome.outputs["review"],
            json!([
                "challenge read a for a",
                "challenge read b for b",
                "challenge read c for c"
            ])
        );
        assert_eq!(host.calls.load(Ordering::SeqCst), 6);
        assert!(host.peak.load(Ordering::SeqCst) <= 2);
    }

    #[tokio::test]
    async fn pipeline_failed_stage_nulls_the_item_and_skips_later_stages() {
        let host = FakeHost::default();
        let def = definition(json!({
            "steps": [{
                "id": "review", "type": "pipeline", "over": "params.items",
                "stages": [
                    {"type": "agent", "prompt": "read {{item}}"},
                    {"type": "agent", "prompt": "challenge {{prev}}"}
                ]
            }]
        }));
        let params = json!({"items": ["a", "FAIL"]});
        let outcome = execute(&def, &params, &host, &NoopObserver, &CancelToken::new())
            .await
            .expect("非 fail_fast：单项失败置 null");
        assert_eq!(outcome.outputs["review"], json!(["challenge read a", null]));
        let prompts = host.prompts.lock().expect("锁未毒化").clone();
        assert!(!prompts.iter().any(|prompt| prompt == "challenge read FAIL"));
    }

    #[tokio::test]
    async fn failed_slot_is_null_by_default_and_fail_fast_aborts() {
        let host = FakeHost::default();
        let def = definition(json!({
            "steps": [{
                "id": "fan", "type": "map", "over": "params.items",
                "step": {"type": "agent", "prompt": "{{item}}"}
            }]
        }));
        let outcome = execute(
            &def,
            &json!({"items": ["ok", "FAIL", "ok"]}),
            &host,
            &NoopObserver,
            &CancelToken::new(),
        )
        .await
        .expect("continue 模式");
        assert_eq!(outcome.outputs["fan"], json!(["ok", null, "ok"]));

        let mut def = def;
        def.fail_fast = true;
        let err = execute(
            &def,
            &json!({"items": ["ok", "FAIL"]}),
            &host,
            &NoopObserver,
            &CancelToken::new(),
        )
        .await
        .expect_err("fail_fast");
        assert_eq!(err.code(), "step_failed");
    }

    /// issue #309：`required` 步骤失败即便 `fail_fast = false` 也必须让 run 失败，
    /// 不能把失败步骤静默置 null 后报 completed。
    #[tokio::test]
    async fn required_step_failure_fails_the_run_even_in_continue_mode() {
        let host = FakeHost::default();
        let def = definition(json!({
            "fail_fast": false,
            "steps": [
                {"id": "must", "type": "agent", "prompt": "FAIL", "required": true},
                {"id": "after", "type": "agent", "prompt": "never", "depends_on": ["must"]}
            ]
        }));
        let err = execute(&def, &json!({}), &host, &NoopObserver, &CancelToken::new())
            .await
            .expect_err("必需步骤失败必须让 run 失败");
        assert_eq!(err.code(), "step_failed");
        assert_eq!(
            host.calls.load(Ordering::SeqCst),
            1,
            "失败后不应继续派发下游步骤"
        );
    }

    /// required 步骤拿到 `null` 输出同样算失败（不是"有结果的空内容"）。
    #[tokio::test]
    async fn required_step_with_null_output_fails_the_run() {
        let host = FakeHost::default();
        let def = definition(json!({
            "fail_fast": false,
            "steps": [{"id": "must", "type": "agent", "prompt": "NULL", "required": true}]
        }));
        let err = execute(&def, &json!({}), &host, &NoopObserver, &CancelToken::new())
            .await
            .expect_err("null 输出不能冒充成功");
        assert_eq!(err.code(), "step_failed");
    }

    /// map 里的 required 子步骤失败也要带崩整次 run（默认 slot=null 语义不适用）。
    #[tokio::test]
    async fn required_map_item_failure_fails_the_run() {
        let host = FakeHost::default();
        let def = definition(json!({
            "fail_fast": false,
            "steps": [{
                "id": "fan", "type": "map", "over": "params.items",
                "step": {"type": "agent", "prompt": "{{item}}", "required": true}
            }]
        }));
        let err = execute(
            &def,
            &json!({"items": ["ok", "FAIL"]}),
            &host,
            &NoopObserver,
            &CancelToken::new(),
        )
        .await
        .expect_err("required map 项失败必须让 run 失败");
        assert_eq!(err.code(), "step_failed");
    }

    /// 输出 schema 校验失败按步骤失败处理：continue 模式置 null，fail_fast 报错。
    #[tokio::test]
    async fn output_schema_mismatch_fails_the_step() {
        let host = FakeHost::default();
        let mut def = definition(json!({
            "steps": [{
                "id": "j", "type": "agent", "prompt": "JSON", "output": "json",
                "schema": {"type": "object", "required": ["answer"],
                           "properties": {"answer": {"type": "string"}}}
            }]
        }));
        let outcome = execute(&def, &json!({}), &host, &NoopObserver, &CancelToken::new())
            .await
            .expect("continue 模式");
        assert_eq!(
            outcome.outputs["j"],
            Value::Null,
            "schema 不符的步骤输出置 null"
        );

        def.fail_fast = true;
        let err = execute(&def, &json!({}), &host, &NoopObserver, &CancelToken::new())
            .await
            .expect_err("fail_fast 下 schema 不符应失败");
        assert_eq!(err.code(), "step_failed");
    }

    #[tokio::test]
    async fn dispatch_limit_marks_extra_slots_null() {
        let host = FakeHost::default();
        let def = definition(json!({
            "limits": {"max_dispatches": 2},
            "steps": [{
                "id": "fan", "type": "map", "over": "params.items",
                "step": {"type": "agent", "prompt": "{{item}}"}
            }]
        }));
        let outcome = execute(
            &def,
            &json!({"items": [1, 2, 3, 4]}),
            &host,
            &NoopObserver,
            &CancelToken::new(),
        )
        .await
        .expect("run 成功");
        assert_eq!(outcome.outputs["fan"], json!(["1", "2", null, null]));
        assert_eq!(host.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn dependencies_and_pass_templating_work() {
        let host = FakeHost::default();
        let def = definition(json!({
            "steps": [
                {"id": "a", "type": "agent", "prompt": "hello {{params.name}}"},
                {"id": "b", "type": "pass", "value": {"echo": "{{steps.a}}"},
                 "depends_on": ["a"]},
                {"id": "c", "type": "agent", "prompt": "{{steps.b.echo}}!",
                 "depends_on": ["b"]}
            ]
        }));
        let outcome = execute(
            &def,
            &json!({"name": "roost"}),
            &host,
            &NoopObserver,
            &CancelToken::new(),
        )
        .await
        .expect("run 成功");
        assert_eq!(outcome.outputs["a"], json!("hello roost"));
        assert_eq!(outcome.outputs["b"], json!({"echo": "hello roost"}));
        assert_eq!(outcome.outputs["c"], json!("hello roost!"));
    }

    #[tokio::test]
    async fn json_output_is_parsed_and_parallel_is_keyed() {
        let host = FakeHost::default();
        let def = definition(json!({
            "steps": [
                {"id": "j", "type": "agent", "prompt": "JSON", "output": "json"},
                {"id": "p", "type": "parallel", "depends_on": ["j"], "steps": [
                    {"id": "left", "type": "agent", "prompt": "L"},
                    {"id": "right", "type": "agent", "prompt": "R"}
                ]}
            ]
        }));
        let outcome = execute(&def, &json!({}), &host, &NoopObserver, &CancelToken::new())
            .await
            .expect("run 成功");
        assert_eq!(outcome.outputs["j"], json!({"ok": true}));
        assert_eq!(outcome.outputs["p"], json!({"left": "L", "right": "R"}));
    }

    #[tokio::test]
    async fn json_parse_failure_retries_once_with_corrective_prompt() {
        let host = FakeHost::default();
        let def = definition(json!({
            "steps": [{"id": "j", "type": "agent", "prompt": "BADJSON", "output": "json"}]
        }));
        let outcome = execute(&def, &json!({}), &host, &NoopObserver, &CancelToken::new())
            .await
            .expect("重试后应成功");
        assert_eq!(outcome.outputs["j"], json!({"ok": true}));
        assert_eq!(host.calls.load(Ordering::SeqCst), 2);
        let prompts = host.prompts.lock().expect("锁未毒化");
        assert!(prompts[1].contains("上一次输出不符合要求"));
    }

    #[tokio::test]
    async fn cancellation_before_dispatch_stops_run() {
        let host = FakeHost::default();
        let cancel = CancelToken::new();
        cancel.cancel();
        let def = definition(json!({
            "steps": [{"id": "a", "type": "agent", "prompt": "x"}]
        }));
        let err = execute(&def, &json!({}), &host, &NoopObserver, &cancel)
            .await
            .expect_err("应取消");
        assert_eq!(err.code(), "workflow_cancelled");
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }
}

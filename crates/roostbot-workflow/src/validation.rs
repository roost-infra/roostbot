//! 定义与参数校验。保存前和 run 前跑**同一套**规则（`docs/design/workflow.md` §4.4）。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::definition::{
    MAX_DEFINITION_BYTES, MAX_STEPS_PER_RUN, OutputFormat, StepAction, StepSpec, WorkflowDefinition,
};

/// 步骤 id 的长度上限（与 `name` 同量级）。
const MAX_STEP_ID: usize = 64;
/// 单条 prompt 的长度上限（字节）。定义整体还有 [`MAX_DEFINITION_BYTES`]。
const MAX_PROMPT_BYTES: usize = 32 * 1024;
/// map / parallel 的嵌套深度上限，防止恶意/误写的深树。
const MAX_NESTING: usize = 4;

/// `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`（不引入 regex 依赖）。
///
/// # Errors
/// 名字为空、过长或含非法字符。
pub fn validate_name(name: &str) -> Result<(), crate::error::WorkflowError> {
    use crate::error::WorkflowError;
    if name.is_empty() || name.len() > 64 {
        return Err(WorkflowError::validation(
            "invalid_name",
            "name 长度必须是 1–64",
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().expect("非空");
    if !first.is_ascii_alphanumeric() {
        return Err(WorkflowError::validation(
            "invalid_name",
            "name 必须以字母或数字开头",
        ));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(WorkflowError::validation(
            "invalid_name",
            "name 只能包含字母、数字、下划线与连字符",
        ));
    }
    Ok(())
}

/// 校验整份定义。
///
/// # Errors
/// 任一规则不满足（返回稳定 `code`）。
pub fn validate(definition: &WorkflowDefinition) -> Result<(), crate::error::WorkflowError> {
    let encoded = serde_json::to_vec(definition)?;
    if encoded.len() > MAX_DEFINITION_BYTES {
        return Err(crate::error::WorkflowError::validation(
            "too_large",
            format!("定义大小 {} 超过上限 {MAX_DEFINITION_BYTES}", encoded.len()),
        ));
    }
    if definition.steps.is_empty() {
        return Err(crate::error::WorkflowError::validation(
            "invalid_step",
            "steps 不能为空",
        ));
    }
    if definition.steps.len() > MAX_STEPS_PER_RUN {
        return Err(crate::error::WorkflowError::validation(
            "too_many_steps",
            format!(
                "步骤数 {} 超过上限 {MAX_STEPS_PER_RUN}",
                definition.steps.len()
            ),
        ));
    }
    if let Some(schema) = &definition.params_schema {
        validate_schema(schema)?;
    }

    let mut ids = BTreeSet::new();
    for step in &definition.steps {
        validate_step_id(&step.id)?;
        if !ids.insert(step.id.clone()) {
            return Err(crate::error::WorkflowError::validation(
                "duplicate_step_id",
                format!("步骤 id 重复: {}", step.id),
            ));
        }
        validate_action(&step.action, 1)?;
    }

    // depends_on 必须存在，且 DAG 无环。
    for step in &definition.steps {
        for dependency in &step.depends_on {
            if !ids.contains(dependency) {
                return Err(crate::error::WorkflowError::validation(
                    "unknown_dependency",
                    format!("步骤 {} 依赖不存在的步骤 {dependency}", step.id),
                ));
            }
            if dependency == &step.id {
                return Err(crate::error::WorkflowError::validation(
                    "cycle",
                    format!("步骤 {} 依赖自己", step.id),
                ));
            }
        }
    }
    ensure_acyclic(&definition.steps)
}

fn validate_step_id(id: &str) -> Result<(), crate::error::WorkflowError> {
    if id.is_empty() || id.len() > MAX_STEP_ID {
        return Err(crate::error::WorkflowError::validation(
            "invalid_step",
            format!("步骤 id 长度必须是 1–{MAX_STEP_ID}"),
        ));
    }
    let mut chars = id.chars();
    let first = chars.next().expect("非空");
    if !first.is_ascii_alphanumeric()
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(crate::error::WorkflowError::validation(
            "invalid_step",
            format!("步骤 id 非法: {id}"),
        ));
    }
    Ok(())
}

fn validate_action(action: &StepAction, depth: usize) -> Result<(), crate::error::WorkflowError> {
    use crate::error::WorkflowError;
    if depth > MAX_NESTING {
        return Err(WorkflowError::validation(
            "invalid_step",
            format!("嵌套深度超过上限 {MAX_NESTING}"),
        ));
    }
    match action {
        StepAction::Agent(agent) => {
            if agent.prompt.trim().is_empty() {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "agent.prompt 不能为空",
                ));
            }
            if agent.prompt.len() > MAX_PROMPT_BYTES {
                return Err(WorkflowError::validation(
                    "too_large",
                    format!("prompt 超过 {MAX_PROMPT_BYTES} 字节"),
                ));
            }
            // `json` 目前与 `text` 走同一条宿主路径；显式匹配一下，
            // 将来新增格式时编译器会提醒补校验。
            match agent.output {
                OutputFormat::Text | OutputFormat::Json => {}
            }
            if let Some(schema) = &agent.schema {
                validate_schema(schema)?;
            }
        }
        StepAction::Map {
            over,
            max_concurrency,
            step,
        } => {
            if over.trim().is_empty() {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "map.over 不能为空",
                ));
            }
            if max_concurrency.is_some_and(|value| value == 0 || value > 32) {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "map.max_concurrency 必须在 1–32",
                ));
            }
            validate_action(&step.action, depth + 1)?;
        }
        StepAction::Parallel { steps } => {
            if steps.is_empty() {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "parallel.steps 不能为空",
                ));
            }
            for step in steps {
                validate_action(&step.action, depth + 1)?;
            }
        }
        StepAction::Pipeline {
            over,
            max_concurrency,
            stages,
        } => {
            if over.trim().is_empty() {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "pipeline.over 不能为空",
                ));
            }
            if max_concurrency.is_some_and(|value| value == 0 || value > 32) {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "pipeline.max_concurrency 必须在 1–32",
                ));
            }
            if stages.is_empty() {
                return Err(WorkflowError::validation(
                    "invalid_step",
                    "pipeline.stages 不能为空",
                ));
            }
            for stage in stages {
                validate_action(&stage.action, depth + 1)?;
            }
        }
        StepAction::Pass { .. } => {}
    }
    Ok(())
}

fn validate_schema(schema: &Value) -> Result<(), crate::error::WorkflowError> {
    jsonschema::validator_for(schema)
        .map(|_| ())
        .map_err(|err| crate::error::WorkflowError::validation("invalid_schema", err.to_string()))
}

/// 按 `params_schema` 校验 run 入参。
///
/// # Errors
/// schema 自身非法或参数违约。
pub fn validate_params(schema: &Value, params: &Value) -> Result<(), crate::error::WorkflowError> {
    use crate::error::WorkflowError;
    let validator = jsonschema::validator_for(schema)
        .map_err(|err| WorkflowError::validation("invalid_schema", err.to_string()))?;
    validator
        .validate(params)
        .map_err(|err| WorkflowError::InvalidParams(err.to_string()))
}

fn ensure_acyclic(steps: &[StepSpec]) -> Result<(), crate::error::WorkflowError> {
    // Kahn：入度为 0 的节点先出队；全部出完则无环。
    let mut indegree: BTreeMap<&str, usize> = steps
        .iter()
        .map(|step| (step.id.as_str(), 0_usize))
        .collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for step in steps {
        for dependency in &step.depends_on {
            *indegree.entry(step.id.as_str()).or_insert(0) += 1;
            dependents
                .entry(dependency.as_str())
                .or_default()
                .push(step.id.as_str());
        }
    }
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter_map(|(id, degree)| (*degree == 0).then_some(*id))
        .collect();
    let mut visited = 0_usize;
    while let Some(id) = ready.pop() {
        visited += 1;
        if let Some(children) = dependents.get(id) {
            for child in children {
                if let Some(degree) = indegree.get_mut(child) {
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        ready.push(child);
                    }
                }
            }
        }
    }
    if visited == steps.len() {
        Ok(())
    } else {
        Err(crate::error::WorkflowError::validation(
            "cycle",
            "depends_on 存在环",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::needless_pass_by_value)] // 测试里直接消费 json! 字面量更好读。
    fn definition(steps: Value) -> WorkflowDefinition {
        serde_json::from_value(json!({"steps": steps})).expect("定义可解析")
    }

    #[test]
    fn accepts_design_example() {
        let def = definition(json!([
            {"id": "holdings", "type": "agent", "prompt": "读持仓", "output": "json"},
            {"id": "news", "type": "map", "over": "params.symbols", "max_concurrency": 4,
             "step": {"type": "agent", "prompt": "查 {{item}}"}},
            {"id": "report", "type": "agent", "prompt": "写报告",
             "depends_on": ["holdings", "news"]}
        ]));
        validate(&def).expect("合法定义");
    }

    #[test]
    fn rejects_duplicate_ids() {
        let def = definition(json!([
            {"id": "a", "type": "pass"},
            {"id": "a", "type": "pass"}
        ]));
        let err = validate(&def).expect_err("应拒绝");
        assert_eq!(err.code(), "duplicate_step_id");
    }

    #[test]
    fn rejects_unknown_dependency_and_cycles() {
        let def = definition(json!([
            {"id": "a", "type": "pass", "depends_on": ["missing"]}
        ]));
        assert_eq!(validate(&def).unwrap_err().code(), "unknown_dependency");

        let def = definition(json!([
            {"id": "a", "type": "pass", "depends_on": ["b"]},
            {"id": "b", "type": "pass", "depends_on": ["a"]}
        ]));
        assert_eq!(validate(&def).unwrap_err().code(), "workflow_cycle");
    }

    #[test]
    fn rejects_empty_prompt_and_bad_name() {
        let def = definition(json!([
            {"id": "a", "type": "agent", "prompt": "   "}
        ]));
        assert_eq!(validate(&def).unwrap_err().code(), "invalid_step");
        assert!(validate_name("bad name").is_err());
        assert!(validate_name("ticker-briefs_1").is_ok());
    }

    #[test]
    fn rejects_invalid_agent_output_schema() {
        let def = definition(json!([
            {"id": "a", "type": "agent", "prompt": "x",
             "schema": {"type": "not-a-json-schema-type"}}
        ]));
        assert_eq!(validate(&def).unwrap_err().code(), "invalid_params_schema");
    }

    #[test]
    fn validates_params_against_schema() {
        let schema = json!({"type": "object", "required": ["tickers"]});
        assert!(validate_params(&schema, &json!({"tickers": ["AAPL"]})).is_ok());
        let err = validate_params(&schema, &json!({})).unwrap_err();
        assert_eq!(err.code(), "invalid_params");
    }
}

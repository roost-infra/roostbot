//! 随二进制发布的内置 workflow（`assets/workflows/*.json`）。
//!
//! 内置定义**不落库**；用户同名保存后在列表里覆盖（shadow）内置项。
//! 解析失败是编译期资源的部署错误，因此这里返回错误而不是 panic。

use crate::definition::WorkflowDefinition;
use crate::error::WorkflowError;
use crate::validation::validate;

/// 一个内置 workflow 的原始 JSON。
#[derive(Debug, Clone, Copy)]
pub struct BuiltinWorkflow {
    pub name: &'static str,
    pub json: &'static str,
}

/// 当前二进制内置的 workflow。
pub const BUILTIN_WORKFLOWS: &[BuiltinWorkflow] = &[
    BuiltinWorkflow {
        name: "ticker-briefs",
        json: include_str!("../../../assets/workflows/ticker-briefs.json"),
    },
    BuiltinWorkflow {
        name: "filing-risk-sweep",
        json: include_str!("../../../assets/workflows/filing-risk-sweep.json"),
    },
    BuiltinWorkflow {
        name: "stock-analysis",
        json: include_str!("../../../assets/workflows/stock-analysis.json"),
    },
];

/// 内置名字（按声明顺序）。
#[must_use]
pub fn builtin_names() -> Vec<&'static str> {
    BUILTIN_WORKFLOWS.iter().map(|entry| entry.name).collect()
}

/// 解析并校验一个内置定义。
///
/// # Errors
/// 资源 JSON 非法或未通过定义校验。
pub fn builtin_definition(entry: &BuiltinWorkflow) -> Result<WorkflowDefinition, WorkflowError> {
    let definition: WorkflowDefinition = serde_json::from_str(entry.json)?;
    validate(&definition)?;
    Ok(definition)
}

/// 按名字找内置定义。找不到 → `Ok(None)`。
///
/// # Errors
/// 找到但资源非法。
pub fn find_builtin(name: &str) -> Result<Option<WorkflowDefinition>, WorkflowError> {
    BUILTIN_WORKFLOWS
        .iter()
        .find(|entry| entry.name == name)
        .map(builtin_definition)
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_valid() {
        for entry in BUILTIN_WORKFLOWS {
            let definition = builtin_definition(entry).expect("内置定义应合法");
            assert!(!definition.steps.is_empty());
            assert_eq!(find_builtin(entry.name).unwrap().unwrap(), definition);
        }
        assert!(find_builtin("nope").unwrap().is_none());
    }
}

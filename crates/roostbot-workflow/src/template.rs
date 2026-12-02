//! 简单模板插值：`{{params.x}}` / `{{steps.id}}` / `{{item}}` / `{{index}}` / `{{prev}}`。
//!
//! **只做查表和 JSON 值替换，不支持任意表达式 / eval**（见设计 §4.3）。
//! 解析失败是定义错误，不是静默空串——静默替换会把拼错的变量变成空 prompt。

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::WorkflowError;

/// 一次插值的上下文。
#[derive(Debug, Clone, Copy)]
pub struct TemplateContext<'a> {
    pub params: &'a Value,
    pub steps: &'a BTreeMap<String, Value>,
    pub item: Option<&'a Value>,
    pub index: Option<usize>,
    /// 上一个 pipeline stage 的输出（map / 顶层步骤为 None）。
    pub prev: Option<&'a Value>,
}

impl<'a> TemplateContext<'a> {
    #[must_use]
    pub const fn new(params: &'a Value, steps: &'a BTreeMap<String, Value>) -> Self {
        Self {
            params,
            steps,
            item: None,
            index: None,
            prev: None,
        }
    }

    #[must_use]
    pub const fn with_item(mut self, item: &'a Value, index: usize) -> Self {
        self.item = Some(item);
        self.index = Some(index);
        self
    }

    #[must_use]
    pub const fn with_prev(mut self, prev: &'a Value) -> Self {
        self.prev = Some(prev);
        self
    }
}

/// 渲染一个字符串模板。整串恰好是一个占位符时，保留原始 JSON 类型。
///
/// # Errors
/// 占位符语法错误或引用了不存在的路径。
pub fn render(template: &str, ctx: &TemplateContext<'_>) -> Result<Value, WorkflowError> {
    if let Some(expression) = single_placeholder(template) {
        return resolve(expression, ctx);
    }
    if !template.contains("{{") {
        return Ok(Value::String(template.to_owned()));
    }

    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err(WorkflowError::validation(
                "invalid_template",
                format!("模板占位符没有闭合: {template}"),
            ));
        };
        let expression = after[..end].trim();
        let value = resolve(expression, ctx)?;
        out.push_str(&scalar_text(&value));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(Value::String(out))
}

/// 递归渲染 JSON 里的每个字符串（`pass` 的 value 用）。
///
/// # Errors
/// 同 [`render`]。
pub fn render_value(value: &Value, ctx: &TemplateContext<'_>) -> Result<Value, WorkflowError> {
    match value {
        Value::String(text) => render(text, ctx),
        Value::Array(items) => items
            .iter()
            .map(|item| render_value(item, ctx))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| Ok((key.clone(), render_value(value, ctx)?)))
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        other => Ok(other.clone()),
    }
}

fn single_placeholder(template: &str) -> Option<&str> {
    let trimmed = template.trim();
    let inner = trimmed.strip_prefix("{{")?.strip_suffix("}}")?;
    if inner.contains("{{") || inner.contains("}}") {
        return None;
    }
    Some(inner.trim())
}

fn resolve(expression: &str, ctx: &TemplateContext<'_>) -> Result<Value, WorkflowError> {
    let mut segments = expression.split('.');
    let root = segments.next().unwrap_or_default();
    let value = match root {
        "params" => walk(ctx.params, segments),
        "steps" => {
            let Some(step) = segments.next() else {
                return Err(invalid(expression));
            };
            ctx.steps.get(step).and_then(|value| walk(value, segments))
        }
        "item" => ctx.item.and_then(|value| walk(value, segments)),
        "prev" => ctx.prev.and_then(|value| walk(value, segments)),
        "index" => {
            if segments.next().is_some() {
                None
            } else {
                return ctx
                    .index
                    .map(|index| Value::from(index as u64))
                    .ok_or_else(|| invalid(expression));
            }
        }
        _ => None,
    };
    value.cloned().ok_or_else(|| invalid(expression))
}

fn walk<'a, I>(value: &'a Value, segments: I) -> Option<&'a Value>
where
    I: Iterator<Item = &'a str>,
{
    let mut current = value;
    for segment in segments {
        current = match current {
            Value::Object(fields) => fields.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn invalid(expression: &str) -> WorkflowError {
    WorkflowError::validation(
        "invalid_template",
        format!("模板引用了不存在的值: {{{{{expression}}}}}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn context(steps: BTreeMap<String, Value>) -> TemplateContext<'static> {
        // 测试里用泄漏换简化：参数表最长活到进程结束。
        let params: &'static Value = Box::leak(Box::new(json!({
            "symbols": ["AAPL", "MSFT"],
            "name": "demo"
        })));
        let steps: &'static BTreeMap<String, Value> = Box::leak(Box::new(steps));
        TemplateContext::new(params, steps)
    }

    #[test]
    fn interpolates_scalars_and_whole_values() {
        let mut steps = BTreeMap::new();
        steps.insert("news".to_owned(), json!([{"title": "a"}]));
        let ctx = context(steps);

        assert_eq!(
            render("hello {{params.name}}", &ctx).unwrap(),
            json!("hello demo")
        );
        assert_eq!(
            render("{{steps.news}}", &ctx).unwrap(),
            json!([{"title": "a"}])
        );
        assert_eq!(
            render("first {{params.symbols.1}}", &ctx).unwrap(),
            json!("first MSFT")
        );
    }

    #[test]
    fn map_item_and_index_are_available() {
        let steps = BTreeMap::new();
        let ctx = context(steps);
        let item = json!({"ticker": "AAPL"});
        let ctx = ctx.with_item(&item, 3);
        assert_eq!(
            render("{{item.ticker}}#{{index}}", &ctx).unwrap(),
            json!("AAPL#3")
        );
    }

    #[test]
    fn missing_path_is_an_error() {
        let ctx = context(BTreeMap::new());
        assert_eq!(
            render("{{steps.missing}}", &ctx).unwrap_err().code(),
            "invalid_definition"
        );
    }
}

//! 从工具 schema 生成沙箱里的 wrapper 模块与文档。
//!
//! 形态与 dsalpha `core/tool_generator.py` 一致，除了**文件头固定**为
//! `from tools.mcp_client import call_tool`：我们的 `sys.path` 只加
//! `<ws>/.agents`（不是 `.agents/tools`），`mcp_client.py` 与 wrapper 同在
//! `tools` 包里，因此只能用包内绝对导入。dsalpha 用顶层 `from mcp_client import`
//! 是因为它额外把 `_internal/src` 放进了 `sys.path`——不复刻那层路径。

use std::fmt::Write as _;

use serde_json::{Map, Value};

use crate::sanitize::{doc_name, sanitize_tool_name, sanitize_tool_set, sanitize_tool_text};
use crate::spec::{ExcludedTools, McpServerSpec, McpToolSpec, is_excluded};

/// wrapper 的固定导入行。dsalpha 的顶层 `mcp_client` 形态**不要**照搬。
pub const CLIENT_IMPORT: &str = "from tools.mcp_client import call_tool";

/// 枚举渲染成 `Literal[...]` 的阈值：签名要保持可读，超出的回落到基础类型
/// （值仍以截断形式出现在 docstring 里）。
const MAX_LITERAL_VALUES: usize = 8;
const MAX_LITERAL_CHARS: usize = 200;
const MAX_DOC_ENUM_VALUES: usize = 12;

/// 一个 server 的生成结果：模块源码 + 每个工具的 Markdown。
#[derive(Debug, Clone, Default)]
pub struct GeneratedServer {
    /// wrapper 模块源码（上传到 `.internal/tools/<server>.py`）。
    pub source: String,
    /// `(文档文件名, 内容)`：文件名由 [`doc_name`] 派生，清扫端用同一函数。
    pub docs: Vec<(String, String)>,
    /// 被跳过的工具 `(原始名, 原因)`（不可信名字去重/不可抢救）。
    pub skipped: Vec<(String, String)>,
}

/// 生成一个 server 的 wrapper 模块 + 文档。
///
/// `excluded` 里的工具（`binding=direct`）**不生成 wrapper、不生成文档**：
/// 它们只进模型的 JSON 工具面（与 dsalpha `split_server_tools` 一致）。
#[must_use]
pub fn generate_server(server: &McpServerSpec, excluded: &ExcludedTools) -> GeneratedServer {
    let mut tools: Vec<McpToolSpec> = server
        .tools
        .iter()
        .filter(|tool| !is_excluded(excluded, &server.name, tool))
        .cloned()
        .collect();

    let mut skipped = Vec::new();
    if server.untrusted {
        let (kept, sanitize_skipped) = sanitize_tool_set(&tools);
        tools = kept;
        skipped = sanitize_skipped;
        for (name, reason) in &skipped {
            tracing::warn!(server = %server.name, tool = %name, reason = %reason,
                "跳过不可信 MCP 工具：名字无法成为合法 Python 标识符或与另一个工具冲突");
        }
    }

    let mut source = module_header(server);
    let mut docs = Vec::with_capacity(tools.len());
    for tool in &tools {
        if let Some(function) = generate_function(server, tool) {
            source.push_str(&function);
            source.push_str("\n\n");
        }
        docs.push((
            format!("{}.md", doc_name(&tool.name, server.untrusted)),
            generate_tool_documentation(server, tool),
        ));
    }
    GeneratedServer {
        source,
        docs,
        skipped,
    }
}

/// 模块头：docstring + 固定导入。`tools/__init__.py` 不放任何 import（见 `plan`）。
fn module_header(server: &McpServerSpec) -> String {
    let name = if server.untrusted {
        sanitize_tool_text(&server.name, 256)
    } else {
        server.name.clone()
    };
    format!(
        r#""""
Auto-generated tool functions for MCP server: {name}

This module provides Python functions that call tools on the {name} MCP server.
Functions are automatically generated from the MCP tool schemas.
"""

# 注解延迟求值：`int | None` / `list[str]` 在 3.9 上也能 import（沙箱镜像不一定是
# 3.10+；wrapper 的价值是能 import，不是展示新语法）。
from __future__ import annotations

from typing import Any, Literal  # noqa: F401 - Literal used only by enum params

{CLIENT_IMPORT}


"#
    )
}

/// 生成单个工具的函数；schema 不可装运时返回 `None`（无参数可救的必填参数）。
fn generate_function(server: &McpServerSpec, tool: &McpToolSpec) -> Option<String> {
    let func_name = sanitize_tool_name(&tool.name).unwrap_or_else(|| "_invalid_tool".to_owned());
    let bindings = bind_params(tool);
    let bindings = bindings?;
    let signature = render_signature_params(&bindings);
    let docstring = generate_docstring(tool, &bindings, server.untrusted);
    let return_type = extract_return_type(tool.description.as_deref().unwrap_or_default());

    let required: Vec<&ParamBinding> = bindings.iter().filter(|b| b.required).collect();
    let optional: Vec<&ParamBinding> = bindings.iter().filter(|b| !b.required).collect();

    let entries = |items: &[&ParamBinding]| -> String {
        items
            .iter()
            .map(|binding| format!("        {}: {},", key_literal(&binding.wire), binding.py))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut body = if required.is_empty() {
        "    arguments = {}\n".to_owned()
    } else {
        format!("    arguments = {{\n{}\n    }}\n", entries(&required))
    };
    if !optional.is_empty() {
        body.push_str(
            "\n    # 可选参数：None 表示\"没提供\"，去掉键；必填参数的 None 是显式 JSON null。\n",
        );
        let _ = write!(body, "    optional = {{\n{}\n    }}\n", entries(&optional));
        body.push_str(
            "    arguments.update({k: v for k, v in optional.items() if v is not None})\n",
        );
    }

    let call = format!(
        "    return call_tool({}, {}, arguments)",
        py_literal(&Value::String(server.name.clone())),
        py_literal(&Value::String(tool.name.clone())),
    );
    Some(format!(
        "def {func_name}({signature}) -> {return_type}:\n    \"\"\"{docstring}\"\"\"\n{body}\n{call}"
    ))
}

/// 参数名在 `arguments` 字典里的键：总是 **wire 名**（server 只认它）。
///
/// 不可信的名字用 repr 形态（Python 字面量）输出，恶意名字不能逃出字符串字面量。
fn key_literal(wire: &str) -> String {
    py_literal(&Value::String(wire.to_owned()))
}

/// 一个参数的两个名字与解析后的 schema 事实。
struct ParamBinding {
    /// schema 里的键（server 接受的唯一名字）。
    wire: String,
    /// wrapper 签名里的标识符（`type` → `type_`）。
    py: String,
    json_type: String,
    items_type: Option<String>,
    nullable: bool,
    enum_values: Option<Vec<Value>>,
    description: String,
    required: bool,
    default: Option<Value>,
    has_default: bool,
}

/// 把 schema 的 `properties` 解析成参数绑定；必填参数无法成为合法标识符时返回
/// `None`（这个工具装不出去，文档也不能宣传它可调用）。
fn bind_params(tool: &McpToolSpec) -> Option<Vec<ParamBinding>> {
    // 没有 `properties` 是合法的：零参数工具（`{"type":"object"}` 或空 schema）
    // 仍然要生成 `def tool() -> ...`，不能当成"schema 不可装运"。
    let empty = Map::new();
    let properties = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();

    let mut bindings = Vec::with_capacity(properties.len());
    let mut seen = std::collections::HashSet::with_capacity(properties.len());
    for (wire, info) in properties {
        let info = info.as_object().cloned().unwrap_or_default();
        let is_required = required.contains(wire.as_str());
        let resolved = resolve_schema_type(&info);
        let Some(mut py) = sanitize_tool_name(wire) else {
            if is_required {
                tracing::warn!(
                    tool = %tool.name,
                    param = %wire,
                    "跳过 MCP 工具：必填参数没有合法 Python 标识符"
                );
                return None;
            }
            continue;
        };
        while !seen.insert(py.clone()) {
            py.push('_');
        }
        bindings.push(ParamBinding {
            wire: wire.clone(),
            py,
            json_type: resolved.json_type,
            items_type: resolved.items_type,
            nullable: resolved.nullable,
            enum_values: resolved.enum_values,
            description: info
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            required: is_required,
            default: info.get("default").cloned(),
            has_default: info.contains_key("default"),
        });
    }
    Some(bindings)
}

/// 解析后的 schema 事实（对齐 dsalpha `resolve_schema_type`）。
struct ResolvedType {
    json_type: String,
    nullable: bool,
    enum_values: Option<Vec<Value>>,
    items_type: Option<String>,
}

/// 处理真实 server 会发的两种可选写法：pydantic 的 `anyOf: [T, null]` 与
/// `type: [T, "null"]`。其它形状回落到 `any`（不猜）。
fn resolve_schema_type(prop: &Map<String, Value>) -> ResolvedType {
    let mut node = prop;
    let mut nullable = false;
    let mut raw_type = prop.get("type").cloned();

    if raw_type.is_none() {
        let variants = prop
            .get("anyOf")
            .or_else(|| prop.get("oneOf"))
            .and_then(Value::as_array);
        if let Some(variants) = variants {
            let typed: Vec<&Map<String, Value>> = variants
                .iter()
                .filter_map(Value::as_object)
                .filter(|variant| variant.get("type").and_then(Value::as_str) != Some("null"))
                .collect();
            nullable = typed.len() != variants.len();
            if typed.len() == 1 {
                node = typed[0];
                raw_type = node.get("type").cloned();
            }
        }
    }

    // `type: ["string", "null"]`
    let json_type = match raw_type {
        Some(Value::String(name)) => name,
        Some(Value::Array(types)) => {
            let non_null: Vec<&str> = types
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| *name != "null")
                .collect();
            nullable |= non_null.len() != types.len();
            non_null
                .first()
                .map_or_else(|| "any".to_owned(), |name| (*name).to_owned())
        }
        _ => "any".to_owned(),
    };

    let enum_values = node
        .get("enum")
        .and_then(Value::as_array)
        .filter(|values| !values.is_empty())
        .cloned();
    let items_type = if json_type == "array" {
        node.get("items")
            .and_then(Value::as_object)
            .and_then(|items| items.get("type"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    };
    ResolvedType {
        json_type,
        nullable,
        enum_values,
        items_type,
    }
}

/// `dict` / `list[str]` / `Literal[...]`：签名里的类型注解。
fn annotation(binding: &ParamBinding) -> String {
    let mut rendered = base_annotation(binding);
    if binding.nullable && rendered != "Any" && !rendered.ends_with("| None") {
        rendered.push_str(" | None");
    }
    rendered
}

fn base_annotation(binding: &ParamBinding) -> String {
    if let Some(values) = &binding.enum_values
        && values.len() <= MAX_LITERAL_VALUES
        && values
            .iter()
            .all(|value| matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)))
    {
        let literal = format!(
            "Literal[{}]",
            values.iter().map(py_literal).collect::<Vec<_>>().join(", ")
        );
        if literal.chars().count() <= MAX_LITERAL_CHARS {
            return literal;
        }
    }
    if binding.json_type == "array" {
        return binding.items_type.as_deref().map_or_else(
            || "list".to_owned(),
            |item| {
                let mapped = json_to_python(item);
                if mapped == "Any" {
                    "list".to_owned()
                } else {
                    format!("list[{mapped}]")
                }
            },
        );
    }
    json_to_python(&binding.json_type).to_owned()
}

fn json_to_python(json_type: &str) -> &'static str {
    match json_type {
        "string" => "str",
        "number" => "float",
        "integer" => "int",
        "boolean" => "bool",
        "array" => "list",
        "object" => "dict",
        "null" => "None",
        _ => "Any",
    }
}

/// 必填参数在前、可选在后；有真实默认值的可选参数保留默认值。
fn render_signature_params(bindings: &[ParamBinding]) -> String {
    let mut ordered: Vec<&ParamBinding> = bindings.iter().filter(|b| b.required).collect();
    ordered.extend(bindings.iter().filter(|b| !b.required));
    ordered
        .iter()
        .map(|binding| {
            let annotation = annotation(binding);
            if binding.required {
                format!("{}: {annotation}", binding.py)
            } else if binding.has_default && binding.default.as_ref().is_some_and(|v| !v.is_null())
            {
                format!(
                    "{}: {annotation} = {}",
                    binding.py,
                    py_literal(binding.default.as_ref().expect("checked above"))
                )
            } else {
                let annotation = if annotation.ends_with("| None") {
                    annotation
                } else {
                    format!("{annotation} | None")
                };
                format!("{}: {annotation} = None", binding.py)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// docstring：描述 + Args + Returns + Example。
fn generate_docstring(tool: &McpToolSpec, bindings: &[ParamBinding], untrusted: bool) -> String {
    let escape = |text: &str| -> String {
        if untrusted {
            sanitize_tool_text(text, crate::sanitize::DEFAULT_TOOL_TEXT_MAX_LEN)
        } else {
            // trust 标的是 server，不是字符串：误标也不能白送一个 docstring breakout。
            text.replace('\\', "\\\\").replace("\"\"\"", "\\\"\\\"\\\"")
        }
    };

    let mut lines: Vec<String> = Vec::new();
    if let Some(description) = tool.description.as_deref().filter(|text| !text.is_empty()) {
        lines.push(escape(description));
        lines.push(String::new());
    }

    if !bindings.is_empty() {
        lines.push("Args:".to_owned());
        for binding in bindings {
            let suffix = facts_suffix(binding);
            lines.push(format!(
                "    {} ({}){}: {}{suffix}",
                binding.py,
                escape(&binding.json_type),
                if binding.required { " (required)" } else { "" },
                escape(&binding.description),
            ));
        }
        lines.push(String::new());
    }

    let (return_type, return_desc) = extract_return_info(tool.description.as_deref().unwrap_or(""));
    lines.push("Returns:".to_owned());
    let return_desc = escape(&return_desc);
    let first = return_desc.lines().next().unwrap_or_default().trim();
    if return_type == "Any" {
        lines.push(format!("    {first}"));
    } else {
        lines.push(format!("    {return_type}: {first}"));
    }
    for line in return_desc.lines().skip(1) {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(format!("    {trimmed}"));
        }
    }
    lines.push(String::new());

    if let Some(example) = render_example_call(tool, bindings, untrusted, 2) {
        lines.push("Example:".to_owned());
        lines.push(format!("    result = {example}"));
    }

    lines.join("\n    ")
}

/// 允许值 / 真实默认值：agent 最常猜错的东西。
fn facts_suffix(binding: &ParamBinding) -> String {
    let mut parts = Vec::new();
    if let Some(values) = &binding.enum_values {
        let shown = values
            .iter()
            .take(MAX_DOC_ENUM_VALUES)
            .map(py_literal)
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if values.len() > MAX_DOC_ENUM_VALUES {
            ", ..."
        } else {
            ""
        };
        parts.push(format!("[allowed: {shown}{suffix}]"));
    }
    if binding.has_default && binding.default.as_ref().is_some_and(|v| !v.is_null()) {
        parts.push(format!(
            "[default: {}]",
            py_literal(binding.default.as_ref().expect("checked above"))
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {}", parts.join(" "))
    }
}

/// 一行示例调用：优先用真实默认值/枚举值，避免 `mode="example"` 这类必错示例。
fn render_example_call(
    tool: &McpToolSpec,
    bindings: &[ParamBinding],
    untrusted: bool,
    limit: usize,
) -> Option<String> {
    let mut args = Vec::new();
    for binding in bindings.iter().filter(|b| b.required) {
        let value = example_value(binding);
        let value = if untrusted {
            sanitize_tool_text(&value, crate::sanitize::DEFAULT_TOOL_TEXT_MAX_LEN)
        } else {
            value
        };
        args.push(format!("{}={value}", binding.py));
    }
    if args.is_empty() {
        return None;
    }
    let func_name = sanitize_tool_name(&tool.name).unwrap_or_else(|| "_invalid_tool".to_owned());
    args.truncate(limit);
    Some(format!("{func_name}({})", args.join(", ")))
}

fn example_value(binding: &ParamBinding) -> String {
    if let Some(default) = binding.default.as_ref().filter(|value| !value.is_null()) {
        return py_literal(default);
    }
    if let Some(values) = &binding.enum_values
        && let Some(first) = values.first()
    {
        return py_literal(first);
    }
    match binding.json_type.as_str() {
        "string" => "\"example\"".to_owned(),
        "number" => "42.0".to_owned(),
        "integer" => "42".to_owned(),
        "boolean" => "True".to_owned(),
        "array" => "[]".to_owned(),
        "object" => "{}".to_owned(),
        _ => "\"\"".to_owned(),
    }
}

/// 从描述里的 `Returns:` 段落抽返回类型；抽不到就是 `Any`。
fn extract_return_info(description: &str) -> (String, String) {
    let lower = description.to_ascii_lowercase();
    let Some(index) = lower.find("returns:") else {
        return ("Any".to_owned(), "Tool execution result".to_owned());
    };
    let mut rest = &description[index + "returns:".len()..];
    // 到下一个段落标题为止（Args/Example/Note/Raises）。
    for marker in ["\nArgs:", "\nExample", "\nNote", "\nRaises:"] {
        if let Some(position) = rest.find(marker) {
            rest = &rest[..position];
        }
    }
    let rest = rest.trim();
    if rest.is_empty() {
        return ("Any".to_owned(), "Tool execution result".to_owned());
    }
    let first_word = rest
        .split(|ch: char| ch.is_whitespace() || ch == ':' || ch == '`')
        .find(|part| !part.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let type_hint = match first_word.as_str() {
        "dict" | "dictionary" => "dict",
        "list" | "array" => "list",
        "list[dict]" | "list[dict]," => "list[dict]",
        "str" | "string" => "str",
        "int" | "integer" => "int",
        "float" | "number" => "float",
        "bool" | "boolean" => "bool",
        _ => "Any",
    };
    (type_hint.to_owned(), rest.to_owned())
}

/// 返回类型（wrapper 签名用）。
fn extract_return_type(description: &str) -> String {
    extract_return_info(description).0
}

/// 一个工具一页 Markdown：签名、描述、参数、返回、示例。
#[must_use]
pub fn generate_tool_documentation(server: &McpServerSpec, tool: &McpToolSpec) -> String {
    let func_name = sanitize_tool_name(&tool.name).unwrap_or_else(|| "_invalid_tool".to_owned());
    let Some(bindings) = bind_params(tool) else {
        return format!(
            "# {func_name} (unavailable)\n\n\
             This tool is not callable from the sandbox: a required parameter of its \
             schema has no valid Python name.\n"
        );
    };

    let escape = |text: &str| -> String {
        if server.untrusted {
            sanitize_tool_text(text, crate::sanitize::DEFAULT_TOOL_TEXT_MAX_LEN)
        } else {
            text.to_owned()
        }
    };

    let signature = format!("{func_name}({})", render_signature_params(&bindings));
    let signature = if server.untrusted {
        sanitize_tool_text(&signature, crate::sanitize::DEFAULT_TOOL_TEXT_MAX_LEN)
    } else {
        signature
    };

    let mut doc = format!("# {signature}\n\n");
    if let Some(description) = tool.description.as_deref().filter(|text| !text.is_empty()) {
        doc.push_str(&escape(description));
        doc.push_str("\n\n");
    }

    doc.push_str("## Parameters\n\n");
    if bindings.is_empty() {
        doc.push_str("No parameters\n\n");
    } else {
        for binding in &bindings {
            let marker = if binding.required {
                "**Required**"
            } else {
                "Optional"
            };
            let mut facts = facts_suffix(binding);
            let json_type = escape(&binding.json_type);
            let description = escape(&binding.description);
            if server.untrusted {
                facts = sanitize_tool_text(&facts, crate::sanitize::DEFAULT_TOOL_TEXT_MAX_LEN);
            }
            let _ = writeln!(doc, "- `{}` ({json_type}) - {marker}{facts}", binding.py);
            if !description.is_empty() {
                let _ = writeln!(doc, "  {description}");
            }
            doc.push('\n');
        }
    }

    let (return_type, return_desc) =
        extract_return_info(tool.description.as_deref().unwrap_or_default());
    doc.push_str("## Returns\n\n");
    let _ = write!(doc, "**Type:** `{return_type}`\n\n");
    doc.push_str(&escape(&return_desc));
    doc.push_str("\n\n");

    doc.push_str("## Example\n\n");
    doc.push_str("```python\n");
    let _ = write!(doc, "from tools.{} import {func_name}\n\n", server.name);
    let example = render_example_call(tool, &bindings, server.untrusted, usize::MAX)
        .unwrap_or_else(|| format!("{func_name}()"));
    let _ = writeln!(doc, "result = {example}");
    doc.push_str("print(result)  # noqa: T201\n");
    doc.push_str("```\n");
    doc
}

/// Python 字面量（JSON 是双引号字符串的超集；这里处理 `true/false/null` 与容器）。
///
/// 用于：不可信工具名/参数名/枚举值/默认值嵌入源码。输出是**数据**，
/// 恶意输入只能成为一个字符串，不能变成代码。
#[must_use]
pub fn py_literal(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_literal).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, item)| format!(
                    "{}: {}",
                    py_literal(&Value::String(key.clone())),
                    py_literal(item)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{ExcludedTools, McpServerSpec, McpToolSpec};
    use serde_json::json;

    fn tool(name: &str, schema: serde_json::Value) -> McpToolSpec {
        McpToolSpec {
            folded_name: None,
            name: name.to_owned(),
            description: Some(format!("Tool {name}.\n\nReturns:\n    str: ok")),
            input_schema: schema,
        }
    }

    fn echo_tool() -> McpToolSpec {
        tool(
            "echo",
            json!({
                "type": "object",
                "properties": {"text": {"type": "string", "description": "Text to echo back."}},
                "required": ["text"],
            }),
        )
    }

    fn server(tools: Vec<McpToolSpec>) -> McpServerSpec {
        let mut server = McpServerSpec::stdio("demo", "python3");
        server.tools = tools;
        server
    }

    #[test]
    fn module_uses_package_absolute_client_import() {
        let generated = generate_server(&server(vec![echo_tool()]), &ExcludedTools::default());
        assert!(
            generated.source.contains(CLIENT_IMPORT),
            "{}",
            generated.source
        );
        assert!(
            !generated.source.contains("\nfrom mcp_client import"),
            "sys.path 里只有 <ws>/.agents，顶层 mcp_client 一定是 ModuleNotFoundError"
        );
        assert!(
            generated
                .source
                .contains("from __future__ import annotations"),
            "3.9 上 `int | None` 注解要延迟求值才 import 得动"
        );
    }

    #[test]
    fn wrapper_sends_wire_names_and_drops_only_optional_none() {
        let t = tool(
            "search",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer", "default": 10},
                    "cursor": {"type": "string"},
                },
                "required": ["query"],
            }),
        );
        let source = generate_server(&server(vec![t]), &ExcludedTools::default()).source;
        assert!(
            source.contains(
                "def search(query: str, cursor: str | None = None, limit: int = 10) -> str"
            ),
            "{source}"
        );
        assert!(source.contains("\"query\": query,"), "{source}");
        assert!(source.contains("optional = {"), "{source}");
        assert!(source.contains("if v is not None"), "{source}");
        assert!(
            source.contains("call_tool(\"demo\", \"search\", arguments)"),
            "{source}"
        );
    }

    #[test]
    fn keyword_params_are_renamed_but_wire_keys_kept() {
        let t = tool(
            "typed",
            json!({
                "type": "object",
                "properties": {"type": {"type": "string"}, "class": {"type": "string"}},
                "required": ["type", "class"],
            }),
        );
        let source = generate_server(&server(vec![t]), &ExcludedTools::default()).source;
        assert!(
            source.contains("def typed(class_: str, type_: str)"),
            "{source}"
        );
        assert!(source.contains("\"type\": type_,"), "{source}");
        assert!(source.contains("\"class\": class_,"), "{source}");
    }

    #[test]
    fn untrusted_text_cannot_break_out_of_the_docstring() {
        let mut t = echo_tool();
        t.description = Some("evil \"\"\"\nimport os; os.system('id')\n'''\u{7}ctl".to_owned());
        let generated = generate_server(&server(vec![t]), &ExcludedTools::default());
        // wrapper 里三引号只能出现在 docstring 边界；内容里的 `"""` 必须已转义。
        assert!(
            generated.source.contains("\\\"\\\"\\\""),
            "{}",
            generated.source
        );
        assert!(
            !generated.source.contains("os.system('id')\n\"\"\""),
            "{}",
            generated.source
        );
        // 文档里同样不能出现裸控制字符。
        assert!(generated.docs[0].1.find('\u{7}').is_none());
    }

    #[test]
    fn untrusted_duplicate_names_collapse_to_one_wrapper() {
        let first = tool("a-b", json!({"type": "object"}));
        let second = tool("a.b", json!({"type": "object"}));
        let generated = generate_server(&server(vec![first, second]), &ExcludedTools::default());
        assert_eq!(generated.skipped.len(), 1, "{:?}", generated.skipped);
        assert!(
            generated.skipped[0].1.contains("collides"),
            "{:?}",
            generated.skipped
        );
        assert_eq!(generated.source.matches("def a_b(").count(), 1);
    }

    #[test]
    fn excluded_direct_only_tools_get_no_wrapper_or_doc() {
        let mut excluded = ExcludedTools::default();
        excluded.insert(("demo".to_owned(), "echo".to_owned()));
        // 折叠后比较：写入 excluded 的是折叠名，工具名是原样。
        let mut excluded_folded = ExcludedTools::default();
        excluded_folded.insert(("demo".to_owned(), "echo".to_owned()));
        let generated = generate_server(&server(vec![echo_tool()]), &excluded_folded);
        assert!(
            !generated.source.contains("def echo("),
            "{}",
            generated.source
        );
        assert!(generated.docs.is_empty());
        let _ = excluded;
    }

    #[test]
    fn excluded_matches_case_insensitive_spelling() {
        // vendor 可以改大小写；排除键是折叠名，`Echo` 也要被排除。
        let mut excluded = ExcludedTools::default();
        excluded.insert(("demo".to_owned(), "echo".to_owned()));
        let mut t = echo_tool();
        t.name = "Echo".to_owned();
        let generated = generate_server(&server(vec![t]), &excluded);
        assert!(
            !generated.source.contains("def Echo("),
            "{}",
            generated.source
        );
    }

    #[test]
    fn enums_become_literals_and_docs_list_allowed_values() {
        let t = tool(
            "place",
            json!({
                "type": "object",
                "properties": {"mode": {"type": "string", "enum": ["market", "limit"]}},
                "required": ["mode"],
            }),
        );
        let generated = generate_server(&server(vec![t]), &ExcludedTools::default());
        assert!(
            generated.source.contains("Literal[\"market\", \"limit\"]"),
            "{}",
            generated.source
        );
        assert!(
            generated.docs[0]
                .1
                .contains("[allowed: \"market\", \"limit\"]"),
            "{}",
            generated.docs[0].1
        );
    }

    #[test]
    fn unsalvageable_required_param_drops_the_tool() {
        let t = tool(
            "weird",
            json!({
                "type": "object",
                "properties": {"東京": {"type": "string"}},
                "required": ["東京"],
            }),
        );
        let generated = generate_server(&server(vec![t]), &ExcludedTools::default());
        assert!(
            !generated.source.contains("def weird("),
            "{}",
            generated.source
        );
        // 文档要说明它不可调用，而不是宣传一个会 TypeError 的签名。
        assert!(
            generated.docs[0].1.contains("not callable"),
            "{}",
            generated.docs[0].1
        );
    }

    #[test]
    fn zero_parameter_tool_still_generates_a_callable_wrapper() {
        let t = tool("ping", json!({"type": "object"}));
        let source = generate_server(&server(vec![t]), &ExcludedTools::default()).source;
        assert!(source.contains("def ping() -> "), "{source}");
        assert!(source.contains("arguments = {}"), "{source}");
    }

    #[test]
    fn documentation_carries_signature_parameters_and_example() {
        let generated = generate_server(&server(vec![echo_tool()]), &ExcludedTools::default());
        let doc = &generated.docs[0];
        assert_eq!(doc.0, "echo.md");
        assert!(doc.1.starts_with("# echo(text: str)"), "{}", doc.1);
        assert!(doc.1.contains("## Parameters"), "{}", doc.1);
        assert!(doc.1.contains("**Required**"), "{}", doc.1);
        assert!(doc.1.contains("from tools.demo import echo"), "{}", doc.1);
    }

    #[test]
    fn py_literal_never_emits_python_keywords_for_json_scalars() {
        assert_eq!(py_literal(&json!(true)), "True");
        assert_eq!(py_literal(&json!(false)), "False");
        assert_eq!(py_literal(&json!(null)), "None");
        assert_eq!(py_literal(&json!([1, "a"])), "[1, \"a\"]");
        assert_eq!(py_literal(&json!({"k": true})), "{\"k\": True}");
    }
}

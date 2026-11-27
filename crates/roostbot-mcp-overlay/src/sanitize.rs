//! 把不可信 server 给的名字/描述变成可以安全嵌入 Python 与 Markdown 的形状。
//!
//! 与 dsalpha `core/mcp_sanitize.py` 同一套规则（本仓库只留生成器需要的部分）：
//! - 名字 → 合法、非关键字的 Python 标识符；无法抢救的返回 `None`；
//! - 描述 → 不能提前终止 docstring、不能带控制字符、长度有上限；
//! - 一组工具名 → 去重（首个保留），冲突的跳过并记录原因。
//!
//! **信任标签标的是 server，不是字符串**：即便调用点误把不可信 server 标成
//! trusted，描述里的 `"""` 也仍会被转义（`wrapper` 里的轻量逃逸分支）。

use crate::spec::McpToolSpec;

/// 不可信工具文本的默认上限（与 dsalpha 一致）。
pub const DEFAULT_TOOL_TEXT_MAX_LEN: usize = 2048;

/// Python 硬关键字（3.12）。命中的名字加 `_` 后缀。
const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Python 软关键字（`match`/`case`/`type`/`_`）：作参数名不合法或语义危险。
const PYTHON_SOFT_KEYWORDS: &[&str] = &["_", "case", "match", "type"];

/// 参数/工具名最长多少（server 可以给任意长的名字，wrapper 里只留可读的）。
const MAX_IDENT_LEN: usize = 128;

/// 把一个名字变成合法、非关键字的 Python 标识符。
///
/// 与 dsalpha 相同的变换：所有非法字符换成 `_`，数字开头补 `_`，关键字加 `_`。
/// 两个不同输入**可以**折叠成同一个标识符——调用方必须再做一次冲突检测
/// （见 [`sanitize_tool_set`] / wrapper 的参数去重）。
#[must_use]
pub fn sanitize_tool_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let mut candidate: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if candidate.len() > MAX_IDENT_LEN {
        candidate.truncate(MAX_IDENT_LEN);
    }
    if candidate.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        candidate.insert(0, '_');
    }
    if candidate.is_empty() || candidate.chars().all(|ch| ch == '_') {
        return None;
    }
    if PYTHON_KEYWORDS.contains(&candidate.as_str())
        || PYTHON_SOFT_KEYWORDS.contains(&candidate.as_str())
    {
        candidate.push('_');
    }
    Some(candidate)
}

/// 文档文件名的派生。写入与清扫共用**同一个**函数，否则"该删的文档"会被漏掉。
///
/// 不可信名字可能带 `..` / `/` 而逃出文档目录，所以那里用 sanitize 后的标识符；
/// trusted 的工具名本身就是合法标识符。
#[must_use]
pub fn doc_name(tool_name: &str, untrusted: bool) -> String {
    if untrusted {
        sanitize_tool_name(tool_name).unwrap_or_else(|| "_invalid_tool".to_owned())
    } else {
        tool_name.to_owned()
    }
}

/// 让不可信文本可以安全放进三引号字符串 / Markdown。
///
/// 顺序要紧：先加倍反斜杠（尾部 `\` 不会吃掉收尾引号），再中和三引号；
/// 反过来做会需要"还原"多打的转义，并误伤输入里本来合法的 `\"`。
#[must_use]
pub fn sanitize_tool_text(text: &str, max_len: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut cleaned: String = text
        .chars()
        .filter(|ch| matches!(ch, '\t' | '\n') || (u32::from(*ch) >= 32 && u32::from(*ch) != 127))
        .collect();
    cleaned = cleaned.replace('\\', "\\\\");
    cleaned = cleaned
        .replace("\"\"\"", "\\\"\\\"\\\"")
        .replace("'''", "\\'\\'\\'");
    if cleaned.chars().count() > max_len {
        cleaned = cleaned.chars().take(max_len).collect();
        cleaned.push_str("…(truncated)");
    }
    cleaned
}

/// 校验 + 去重一组不可信工具名。
///
/// 返回 `(保留的工具, 跳过的 (名字, 原因))`；保留顺序与输入一致，首个胜出。
#[must_use]
pub fn sanitize_tool_set(tools: &[McpToolSpec]) -> (Vec<McpToolSpec>, Vec<(String, String)>) {
    let mut kept = Vec::with_capacity(tools.len());
    let mut skipped = Vec::new();
    let mut seen = std::collections::HashSet::with_capacity(tools.len());
    for tool in tools {
        let Some(sanitized) = sanitize_tool_name(&tool.name) else {
            skipped.push((
                tool.name.clone(),
                "name is not a valid Python identifier".to_owned(),
            ));
            continue;
        };
        if !seen.insert(sanitized.clone()) {
            skipped.push((
                tool.name.clone(),
                format!("sanitized name {sanitized:?} collides with another tool"),
            ));
            continue;
        }
        kept.push(tool.clone());
    }
    (kept, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_legal_python_identifiers() {
        assert_eq!(sanitize_tool_name("echo").as_deref(), Some("echo"));
        assert_eq!(sanitize_tool_name("foo-bar").as_deref(), Some("foo_bar"));
        assert_eq!(sanitize_tool_name("foo.bar").as_deref(), Some("foo_bar"));
        assert_eq!(sanitize_tool_name("1st").as_deref(), Some("_1st"));
        assert_eq!(sanitize_tool_name("class").as_deref(), Some("class_"));
        assert_eq!(sanitize_tool_name("type").as_deref(), Some("type_"));
        assert_eq!(sanitize_tool_name("東京"), None);
        assert_eq!(sanitize_tool_name("___"), None);
        assert_eq!(sanitize_tool_name(""), None);
    }

    #[test]
    fn text_cannot_escape_a_triple_quoted_string() {
        let cleaned = sanitize_tool_text("a \"\"\" b ''' c \\", DEFAULT_TOOL_TEXT_MAX_LEN);
        assert!(!cleaned.contains("\"\"\""), "{cleaned}");
        assert!(!cleaned.contains("'''"), "{cleaned}");
        assert!(cleaned.ends_with("\\\\"), "反斜杠要加倍: {cleaned}");
        assert_eq!(sanitize_tool_text("a\u{7}b", 100), "ab");
    }

    #[test]
    fn text_is_length_capped_with_a_marker() {
        let cleaned = sanitize_tool_text(&"x".repeat(32), 8);
        assert!(cleaned.starts_with("xxxxxxxx"), "{cleaned}");
        assert!(cleaned.ends_with("…(truncated)"), "{cleaned}");
    }

    #[test]
    fn tool_sets_drop_collisions_and_unsalvageable_names() {
        let tool = |name: &str| McpToolSpec {
            folded_name: None,
            name: name.to_owned(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
        };
        let (kept, skipped) = sanitize_tool_set(&[tool("a-b"), tool("a.b"), tool("東京")]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "a-b");
        assert_eq!(skipped.len(), 2);
        // 文档文件名与写入端共用同一个派生。
        assert_eq!(doc_name("a-b", true), "a_b");
        assert_eq!(doc_name("a-b", false), "a-b");
    }
}

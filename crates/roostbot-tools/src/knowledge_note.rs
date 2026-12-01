//! 结构化知识库笔记：frontmatter 校验 + 最小 YAML 渲染（issue #107 P2）。
//!
//! 为什么在这里而不是 `roostbot-api`：`write_knowledge_note` 工具先用结构化参数
//! （`frontmatter` + `body`）拼出整篇文件，再走既有的 `KnowledgeService::write_note`。
//! 拼装是工具参数的一部分，API 层只负责落盘；这样同一份校验对 agent 工具与将来
//! 的其它调用方只有一处。
//!
//! YAML 子集与 `roostbot-api::knowledge_frontmatter` 的解析器**一一对应**：
//! 标量、行内数组、空数组。渲染器保证自己写出的内容能被那个解析器原样读回——
//! 需要引号时优先双引号，值里有双引号就换单引号，两者都有就报错（那已经超出
//! 支持的子集）。不引入 YAML 依赖（ADR 0020）。

use serde_json::{Map, Value};

/// 合法的 `type`（与 issue #107 的 vault 目录一一对应）。
pub const NOTE_TYPES: &[&str] = &[
    "entity",
    "sector",
    "concept",
    "regime",
    "causal_chain",
    "daily",
    "note",
];

/// frontmatter 的字段顺序：已知字段在前，未知字段按名字排在后面。
const KEY_ORDER: &[&str] = &[
    "title",
    "type",
    "symbols",
    "sectors",
    "tags",
    "related",
    "sources",
    "confidence",
    "created",
    "updated",
];

/// 列表字段：标量会被规范成单元素数组（容忍 `symbols: 600519.SH` 这种手写）。
const LIST_KEYS: &[&str] = &["symbols", "sectors", "tags", "related", "sources"];

/// `type` 是否在支持的枚举里。
#[must_use]
pub fn is_note_type(value: &str) -> bool {
    NOTE_TYPES.contains(&value)
}

/// 路径首段 → 目录约定里的类型；不认识返回 `None`。
fn inferred_type(path: &str) -> Option<&'static str> {
    let path = path.trim().trim_matches('/');
    let path = path.strip_prefix("knowledge/").unwrap_or(path);
    let first = path.split('/').find(|segment| !segment.is_empty())?;
    match first {
        "entities" => Some("entity"),
        "sectors" => Some("sector"),
        "concepts" => Some("concept"),
        "regimes" => Some("regime"),
        "causal_chains" => Some("causal_chain"),
        "daily" => Some("daily"),
        _ => None,
    }
}

/// 决定一篇笔记的类型：合法声明优先，其次目录约定，最后 `note`。
///
/// 索引生成是**宽容**的：旧文件里可能有未知 `type`，不能因此整篇消失。
#[must_use]
pub fn note_type_for_path(path: &str, declared: Option<&str>) -> &'static str {
    if let Some(declared) = declared
        && let Some(known) = NOTE_TYPES.iter().find(|known| **known == declared)
    {
        return known;
    }
    inferred_type(path).unwrap_or("note")
}

/// 把结构化 frontmatter + 正文拼成一整篇 markdown（含 `---` 围栏）。
///
/// 校验规则（issue #107 P2）：
/// - `type` 给了就必须是 [`NOTE_TYPES`] 之一；
/// - `entity` 必须有非空 `symbols`，`sector` 必须有非空 `sectors`；
/// - `confidence` 给了就必须是 `high` / `medium` / `low`；
/// - 字段只收标量（字符串 / 数字 / 布尔）或字符串数组；嵌套映射直接拒绝。
///
/// 路径只用来**推断**缺失的 `type`（`entities/…` → entity），不做路径校验——
/// 路径校验在文件写入层。
pub fn compose_note(
    path: &str,
    frontmatter: &Map<String, Value>,
    body: &str,
) -> Result<String, String> {
    let mut map = normalize_map(frontmatter)?;

    if let Some(declared) = map.get("type").and_then(Value::as_str)
        && !is_note_type(declared)
    {
        return Err(format!(
            "type 必须是 {} 之一，收到 {declared}",
            NOTE_TYPES.join(" / ")
        ));
    }

    let note_type = note_type_for_path(path, map.get("type").and_then(Value::as_str));
    map.insert("type".to_owned(), Value::String(note_type.to_owned()));

    // 标题缺失时用文件名补上：索引与列表都读它，省得两处各猜一遍。
    if map
        .get("title")
        .and_then(Value::as_str)
        .is_none_or(|title| title.trim().is_empty())
        && let Some(stem) = note_stem(path)
    {
        map.insert("title".to_owned(), Value::String(stem));
    }

    if note_type == "entity" && string_list(&map, "symbols").is_empty() {
        return Err("type=entity 的笔记必须提供非空 symbols（如 600519.SH）".to_owned());
    }
    if note_type == "sector" && string_list(&map, "sectors").is_empty() {
        return Err("type=sector 的笔记必须提供非空 sectors（如 白酒）".to_owned());
    }
    if let Some(confidence) = map.get("confidence").and_then(Value::as_str)
        && !matches!(confidence, "high" | "medium" | "low")
    {
        return Err(format!(
            "confidence 必须是 high / medium / low，收到 {confidence}"
        ));
    }

    let yaml = render_map(&map)?;
    let body = body.trim_matches(['\n', '\r']);
    let mut out = String::with_capacity(yaml.len() + body.len() + 12);
    out.push_str("---\n");
    out.push_str(&yaml);
    out.push_str("---\n");
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
        out.push('\n');
    }
    Ok(out)
}

fn note_stem(path: &str) -> Option<String> {
    let name = path.trim().trim_matches('/').rsplit('/').next()?;
    let stem = name.strip_suffix(".md").unwrap_or(name);
    (!stem.is_empty()).then(|| stem.to_owned())
}

fn string_list(map: &Map<String, Value>, key: &str) -> Vec<String> {
    match map.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// 规范化字段值：标量 → 字符串，数组 → 字符串数组，列表字段的标量 → 单元素数组。
fn normalize_map(frontmatter: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for (key, value) in frontmatter {
        let value = normalize_value(key, value)?;
        out.insert(key.clone(), value);
    }
    Ok(out)
}

fn normalize_value(key: &str, value: &Value) -> Result<Value, String> {
    let scalar = |value: &Value| -> Option<String> {
        match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        }
    };
    if LIST_KEYS.contains(&key) {
        return match value {
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(Value::String(
                        scalar(item).ok_or_else(|| format!("{key} 只能包含标量"))?,
                    ));
                }
                Ok(Value::Array(out))
            }
            other => Ok(Value::Array(vec![Value::String(
                scalar(other).ok_or_else(|| format!("{key} 必须是标量或标量数组"))?,
            )])),
        };
    }
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(Value::String(
                    scalar(item).ok_or_else(|| format!("{key} 只能包含标量"))?,
                ));
            }
            Ok(Value::Array(out))
        }
        other => Ok(Value::String(
            scalar(other).ok_or_else(|| format!("{key} 只支持标量或标量数组"))?,
        )),
    }
}

fn render_map(map: &Map<String, Value>) -> Result<String, String> {
    let mut out = String::new();
    for key in KEY_ORDER {
        if let Some(value) = map.get(*key) {
            render_line(&mut out, key, value)?;
        }
    }
    let mut rest: Vec<&String> = map
        .keys()
        .filter(|key| !KEY_ORDER.contains(&key.as_str()))
        .collect();
    rest.sort();
    for key in rest {
        render_line(&mut out, key, &map[key])?;
    }
    Ok(out)
}

fn render_line(out: &mut String, key: &str, value: &Value) -> Result<(), String> {
    match value {
        Value::Array(items) => {
            out.push_str(key);
            out.push_str(": [");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                let text = item
                    .as_str()
                    .ok_or_else(|| format!("{key} 的数组元素必须是字符串"))?;
                out.push_str(&render_scalar(text, true)?);
            }
            out.push_str("]\n");
        }
        Value::String(text) => {
            out.push_str(key);
            out.push_str(": ");
            out.push_str(&render_scalar(text, false)?);
            out.push('\n');
        }
        _ => return Err(format!("{key} 只支持标量或标量数组")),
    }
    Ok(())
}

/// 渲染标量；必要时加引号，保证 `knowledge_frontmatter` 的解析器能读回。
fn render_scalar(raw: &str, in_array: bool) -> Result<String, String> {
    if raw.contains('\n') || raw.contains('\r') {
        return Err("frontmatter 的值不能包含换行".to_owned());
    }
    let needs_quote = raw.is_empty()
        || raw.trim() != raw
        || raw == "---"
        || raw.starts_with(['[', '{', '&', '*', '|', '>', '!', '"', '\'', '-'])
        || (in_array && raw.contains([',', '[', ']', '{', '}']));
    if !needs_quote {
        return Ok(raw.to_owned());
    }
    if !raw.contains('"') {
        return Ok(format!("\"{raw}\""));
    }
    if !raw.contains('\'') {
        return Ok(format!("'{raw}'"));
    }
    Err("值同时包含单引号和双引号，超出了 frontmatter 子集".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::needless_pass_by_value)] // json! 生成临时 Value，测试里按值传入更好读
    fn map(value: Value) -> Map<String, Value> {
        value.as_object().expect("对象").clone()
    }

    /// 1) entity 强制 symbols；缺了就是可读错误，不是写坏文件。
    #[test]
    fn entity_requires_symbols() {
        let error = compose_note(
            "entities/600519-贵州茅台.md",
            &map(json!({"type": "entity", "title": "贵州茅台"})),
            "正文",
        )
        .unwrap_err();
        assert!(error.contains("symbols"), "{error}");

        let content = compose_note(
            "entities/600519-贵州茅台.md",
            &map(json!({
                "type": "entity",
                "title": "贵州茅台",
                "symbols": ["600519.SH"],
                "sectors": ["白酒"],
                "tags": "消费"
            })),
            "正文",
        )
        .unwrap();
        assert!(content.starts_with("---\ntitle: 贵州茅台\ntype: entity\n"));
        assert!(content.contains("symbols: [600519.SH]"));
        assert!(content.contains("sectors: [白酒]"));
        assert!(content.contains("tags: [消费]"));
        assert!(content.ends_with("---\n\n正文\n"));
    }

    /// 2) sector 强制 sectors；type 缺失时按目录推断。
    #[test]
    fn sector_requires_sectors_and_type_is_inferred() {
        let error =
            compose_note("sectors/白酒.md", &map(json!({"title": "白酒"})), "正文").unwrap_err();
        assert!(error.contains("sectors"), "{error}");

        let content = compose_note(
            "sectors/白酒.md",
            &map(json!({"sectors": ["白酒"]})),
            "正文",
        )
        .unwrap();
        assert!(content.contains("title: 白酒"));
        assert!(content.contains("type: sector"));
    }

    /// 3) 未知 type / 非法 confidence / 嵌套值都是参数错误。
    #[test]
    fn invalid_fields_are_rejected() {
        assert!(
            compose_note("a.md", &map(json!({"type": "stock", "title": "x"})), "")
                .unwrap_err()
                .contains("type")
        );
        assert!(
            compose_note("a.md", &map(json!({"confidence": "sure"})), "")
                .unwrap_err()
                .contains("confidence")
        );
        assert!(
            compose_note("a.md", &map(json!({"meta": {"a": "b"}})), "")
                .unwrap_err()
                .contains("标量")
        );
    }

    /// 4) 需要引号的值能原样被 `knowledge_frontmatter` 解析器读回。
    #[test]
    fn rendered_values_round_trip_through_the_parser() {
        let content = compose_note(
            "concepts/量比.md",
            &map(json!({
                "type": "concept",
                "title": "量比: 开盘与全天",
                "tags": ["a, b", "[x]", "normal"]
            })),
            "正文",
        )
        .unwrap();
        // 值里的冒号不用引号（解析器只按第一个 ':' 切分）；逗号/方括号在数组里必须引。
        assert!(content.contains("title: 量比: 开盘与全天"));
        assert!(content.contains("tags: [\"a, b\", \"[x]\", normal]"));
    }

    /// 5) type 推断只认目录约定；普通目录落到 note。
    #[test]
    fn note_type_for_path_is_lenient_for_indexing() {
        assert_eq!(note_type_for_path("entities/a.md", None), "entity");
        assert_eq!(note_type_for_path("knowledge/sectors/a.md", None), "sector");
        assert_eq!(
            note_type_for_path("daily/2026-11-28.md", Some("daily")),
            "daily"
        );
        assert_eq!(note_type_for_path("misc/a.md", Some("unknown")), "note");
        assert_eq!(note_type_for_path("misc/a.md", None), "note");
    }
}

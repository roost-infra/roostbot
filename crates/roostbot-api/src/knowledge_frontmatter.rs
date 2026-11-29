//! knowledge note 的 frontmatter 解析（P0）。
//!
//! 刻意手写、**不进 YAML 依赖**：Cargo.lock 里没有 YAML 引擎，而 P0 只要
//! `title` / `type` / `symbols` / `sectors` 这几项（`docs/adr/0020`）。支持的子集就是
//! issue #107 用到的三种写法：
//!
//! ```text
//! ---
//! title: 贵州茅台            # 标量：按第一个 ':' 切分，值里可以有冒号/中文
//! type: entity
//! symbols: [600519.SH]       # 行内数组（元素可带引号）
//! tags:                      # 块数组
//!   - 消费
//!   - 护城河
//! ---
//! ```
//!
//! `---` 的判定口径与 [`crate::skills_sync::parse_frontmatter`] 一致（第一行必须是单独的
//! `---`，闭合行也必须是单独的 `---`），但**不复用**那个函数：它只认 name/description 两个
//! 标量，多一个字段就得改它的返回值形状。
//!
//! 三种结果把"没有"和"坏了"分开，接口因此不会 500 也不会丢条目：
//!
//! - [`Frontmatter::Absent`]：没有 frontmatter → 回 `{}`；
//! - [`Frontmatter::Parsed`]：解析成功，可能是空对象；
//! - [`Frontmatter::Invalid`]：有 `---` 但内容不在子集里（缺闭合行、嵌套映射、
//!   括号/引号不闭合、块标量/锚点……）→ 回 `null`。

use serde_json::{Map, Value, json};

/// frontmatter 的围栏标记。
const FENCE: &str = "---";

/// 一篇 note 的 frontmatter 解析结果。[`Frontmatter::Invalid`] 与
/// [`Frontmatter::Absent`] 必须是两种结果：前者回 `null`（有但坏了），后者回 `{}`（没有）。
#[derive(Debug, Clone, PartialEq)]
pub enum Frontmatter {
    /// 第一行不是 `---`：这篇 note 没有 frontmatter。
    Absent,
    /// 解析成功。键按出现顺序保留，标量一律是字符串、数组一律是字符串数组。
    Parsed(Map<String, Value>),
    /// 有 `---`，但内容超出了本模块支持的子集。
    Invalid,
}

impl Frontmatter {
    /// 接口里的 `frontmatter` 字段：`{}` / 对象 / `null`。
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Absent => json!({}),
            Self::Parsed(map) => Value::Object(map.clone()),
            Self::Invalid => Value::Null,
        }
    }

    /// 解析成功时给出键值表；`Absent` / `Invalid` 都是 `None`。
    #[must_use]
    pub fn map(&self) -> Option<&Map<String, Value>> {
        match self {
            Self::Parsed(map) => Some(map),
            Self::Absent | Self::Invalid => None,
        }
    }
}

/// 解析整篇 note 的 frontmatter（正文不参与判定）。
#[must_use]
pub fn parse(content: &str) -> Frontmatter {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some(FENCE) {
        return Frontmatter::Absent;
    }
    let mut body: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines {
        // 与 skills_sync 同口径：整行就是 `---` 才算闭合。
        if line.trim() == FENCE {
            closed = true;
            break;
        }
        body.push(line);
    }
    if !closed {
        // 缺闭合行 = 脏 YAML（不是"没有 frontmatter"）。
        return Frontmatter::Invalid;
    }
    parse_body(&body).map_or(Frontmatter::Invalid, Frontmatter::Parsed)
}

/// 解析围栏之间的键值行。`None` = 不在子集里（上层翻成 [`Frontmatter::Invalid`]）。
fn parse_body(lines: &[&str]) -> Option<Map<String, Value>> {
    let mut map = Map::new();
    // 正在收集块数组的 key（`key:` 的下一批 `- item` 挂在这里）。
    let mut block_key: Option<String> = None;
    // 第一条键的缩进就是基准；更深的非列表行意味着嵌套映射，不在子集里。
    let mut base_indent: Option<usize> = None;

    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "-" || trimmed.starts_with("- ") {
            let items = map.get_mut(block_key.as_ref()?);
            let Some(Value::Array(items)) = items else {
                return None;
            };
            let item = trimmed.strip_prefix('-').unwrap_or_default().trim();
            if item.is_empty() {
                continue;
            }
            // `- key: value` 是"列表里再放映射"，同样不在子集里。
            if item.contains(": ") {
                return None;
            }
            items.push(Value::String(scalar(item)?));
            continue;
        }

        let indent = raw.len() - raw.trim_start().len();
        match base_indent {
            None => base_indent = Some(indent),
            Some(base) if indent > base => return None,
            Some(_) => {}
        }

        let (key, value) = trimmed.split_once(':')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        block_key = None;
        let value = value.trim();

        if let Some(rest) = value.strip_prefix('[') {
            // 行内数组：必须闭合，元素可以带引号。
            let inner = rest.strip_suffix(']')?;
            map.insert(key.to_owned(), Value::Array(parse_inline_array(inner)?));
            continue;
        }
        if value.is_empty() {
            // `key:`：先当空数组（`related:` 这种写法很常见），后面跟着的
            // `- item` 往这里追加；一个都没有就仍是空数组。
            map.insert(key.to_owned(), Value::Array(Vec::new()));
            block_key = Some(key.to_owned());
            continue;
        }
        if value.starts_with(['{', '&', '*', '|', '>', '!']) {
            // 行内映射 / 锚点 / 别名 / 块标量 / 标签：都不在子集里。
            return None;
        }
        map.insert(key.to_owned(), Value::String(scalar(value)?));
    }

    Some(map)
}

/// 解析 `[...]` 里的元素：逗号分隔、尊重引号；嵌套数组/映射与未闭合的引号都算越界。
fn parse_inline_array(inner: &str) -> Option<Vec<Value>> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(open) => {
                current.push(ch);
                if ch == open {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' => {
                    push_item(&mut items, &current)?;
                    current.clear();
                }
                '[' | ']' | '{' | '}' => return None,
                _ => current.push(ch),
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    push_item(&mut items, &current)?;
    Some(items)
}

/// 追加一个数组元素；空元素（`[]`、`[a, b,]` 的尾巴）直接跳过。
fn push_item(items: &mut Vec<Value>, raw: &str) -> Option<()> {
    let item = scalar(raw)?;
    if !item.is_empty() {
        items.push(Value::String(item));
    }
    Some(())
}

/// 标量的规范化：去一层引号，引号不配对（脏 YAML）就 `None`。
///
/// 只在**整个值**被引号包住时去引号；`it's` 这种引号在词中间的原样保留。
fn scalar(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let Some(open) = raw.chars().next().filter(|ch| *ch == '"' || *ch == '\'') else {
        return Some(raw.to_owned());
    };
    let inner = raw.strip_prefix(open)?.strip_suffix(open)?;
    // 里面还有同种引号 = 需要转义规则，不在子集里。
    if inner.contains(open) {
        return None;
    }
    Some(inner.to_owned())
}

/// 取一个字符串字段（缺失或不是字符串 → `None`）。
#[must_use]
pub fn text(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)?.as_str().map(str::to_owned)
}

/// 取一个字符串数组字段。数组取全部字符串元素；写成单个字符串也当一行（容忍
/// `symbols: 600519.SH` 这种手写）；缺失 → 空。
#[must_use]
pub fn strings(map: &Map<String, Value>, key: &str) -> Vec<String> {
    match map.get(key) {
        Some(Value::String(value)) => vec![value.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(content: &str) -> Map<String, Value> {
        match parse(content) {
            Frontmatter::Parsed(map) => map,
            other => panic!("应为 Parsed，实际 {other:?}"),
        }
    }

    /// 1) 第一行不是 `---` → 没有 frontmatter（回 `{}`，不是 null）。
    #[test]
    fn absent_without_leading_fence() {
        assert_eq!(parse("# 标题\n正文"), Frontmatter::Absent);
        assert_eq!(parse(""), Frontmatter::Absent);
        assert_eq!(parse("---\n"), Frontmatter::Invalid, "只有开头没有闭合");
        assert_eq!(parse(" --- \nx: 1\n---\n").to_json(), json!({"x": "1"}));
    }

    /// 2) 三种写法：标量（中文 / 值里带冒号）、行内数组（带引号）、块数组。
    #[test]
    fn parses_the_supported_subset() {
        let map = parsed(
            "---\n\
             title: 贵州茅台\n\
             type: entity\n\
             note: a: b: c\n\
             symbols: [600519.SH, \"000001.SZ\", '600036.SH']\n\
             tags:\n\
               - 消费\n\
               - 护城河\n\
             empty: []\n\
             blank:\n\
             # 注释行\n\
             ---\n正文\n",
        );
        assert_eq!(text(&map, "title").as_deref(), Some("贵州茅台"));
        assert_eq!(text(&map, "type").as_deref(), Some("entity"));
        // 值里的冒号保留（只按第一个 ':' 切分）。
        assert_eq!(text(&map, "note").as_deref(), Some("a: b: c"));
        assert_eq!(
            strings(&map, "symbols"),
            vec!["600519.SH", "000001.SZ", "600036.SH"]
        );
        assert_eq!(strings(&map, "tags"), vec!["消费", "护城河"]);
        // 空数组两种写法都算空数组（`tags:` 后面没有元素也是 []）。
        assert_eq!(map["empty"], json!([]));
        assert_eq!(map["blank"], json!([]));

        // 收尾围栏之后的正文不参与解析。
        assert!(!map.contains_key("正文"));
    }

    /// 3) 空 frontmatter（只有两行围栏）→ 空对象。
    #[test]
    fn empty_fence_is_empty_object() {
        assert_eq!(parse("---\n---\n正文"), Frontmatter::Parsed(Map::new()));
        assert_eq!(parse("---\n---\n").to_json(), json!({}));
    }

    /// 4) 脏 YAML：缺闭合行、无冒号的行、括号/引号不闭合、嵌套映射、块标量。
    #[test]
    fn dirty_yaml_is_invalid_not_empty() {
        for content in [
            "---\ntitle: x\n正文没有闭合",
            "---\n没有冒号的一行\n---\n",
            "---\ntags: [a, b\n---\n",
            "---\ntitle: \"没闭合\n---\n",
            "---\nmeta:\n  author: alice\n---\n",
            "---\ntitle: >\n  多行\n---\n",
            "---\n- 孤儿列表项\n---\n",
            "---\n: 空键\n---\n",
        ] {
            assert_eq!(
                parse(content),
                Frontmatter::Invalid,
                "应判脏 YAML: {content:?}"
            );
        }
        // 脏 YAML 在接口里是 null，不是 {}（前端能区分"没有"与"坏了"）。
        assert_eq!(parse("---\n没有冒号\n---\n").to_json(), Value::Null);
    }

    /// 5) 非字符串字段的容忍：`symbols` 写成单个字符串也当一行。
    #[test]
    fn strings_tolerates_scalar() {
        let map = parsed("---\nsymbols: 600519.SH\nsectors:\n---\n");
        assert_eq!(strings(&map, "symbols"), vec!["600519.SH"]);
        assert!(strings(&map, "sectors").is_empty());
        assert!(text(&map, "sectors").is_none());
        assert_eq!(text(&map, "missing"), None);
    }
}

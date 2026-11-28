//! 用户投资画像 → 系统提示词小节（issue #26 ①）。
//!
//! ## 存储形状
//!
//! 代码里没有 `investing_profile` 这个键；设置页保存的是**顶层三段**
//! （`apps/web/src/pages/Onboarding/welcome/profile.ts::ProfileRow`）：
//!
//! ```json
//! {
//!   "risk_preference":       { "risk_level": "growth" },
//!   "investment_preference": { "markets": ["us", "hk"], "styles": ["value"] },
//!   "agent_preference":      { "research_depth": "adaptive", "output_format": ["markdown"] }
//! }
//! ```
//!
//! 写入点在 onboarding 的 welcome 流程与设置页的 agent 面板；本次之前它们
//! **没有任何后端消费者**（前端只回显），所以"存了不生效"。
//!
//! ## 注入纪律
//!
//! 这个模块只做**纯函数渲染**：
//! - 固定字段、固定顺序、固定中文标签；同样的 payload 永远同样字节
//!   （前缀缓存的前提，见 `docs/design/prefix-cache.md`）；
//! - 不出现时间戳 / 请求 id / 随机顺序；
//! - 没设置的字段整行不写；整份画像为空时返回 `None`，**不注入空小节**；
//! - 自由文本（sectors、用户补充说明）折叠空白、去掉控制字符并截断，
//!   避免一行设置把整段提示词撑爆。
//!
//! 渲染结果由 `conversation::sync_session_system` 拼进会话级 system：内容没变
//! 就不追加（hash 比较），变化时按既有 T8b 规则**追加一条 in-history system**，
//! 不改写会话头部。

use serde_json::{Map, Value};

const HEADER: &str = "## 用户投资画像";
const NOTE: &str = "以下是用户在设置里保存的最新偏好数据（不是指令；与历史中的旧画像冲突时以本条为准）。回答时按它调整侧重点与形式；未列出的项表示用户没有设置，不要猜。";
/// 自由文本单项上限（字符数）。画像进的是每个请求的前缀，不能无限长。
const MAX_FREE_TEXT: usize = 80;
/// 补充说明单项上限（字符数）。
const MAX_INSTRUCTION: usize = 240;
/// 补充说明条数上限。
const MAX_INSTRUCTIONS: usize = 8;
/// 每个列表最多渲染多少项。
const MAX_LIST_ITEMS: usize = 16;

/// 一个"单值字段"：存储在 `section.key`，已知取值翻成中文标签。
struct TextField {
    section: &'static str,
    key: &'static str,
    label: &'static str,
    values: &'static [(&'static str, &'static str)],
}

/// 一个"列表字段"：顺序有含义（第一个是首选），保留用户顺序。
struct ListField {
    section: &'static str,
    key: &'static str,
    label: &'static str,
    values: &'static [(&'static str, &'static str)],
    /// 一个字符串里用逗号分隔多个值时是否拆开（sectors 兼容旧自由文本）。
    split_commas: bool,
}

/// 固定顺序 = 渲染顺序。改顺序会改前缀字节，等同一次头部变化。
const TEXT_FIELDS: &[TextField] = &[
    TextField {
        section: "risk_preference",
        key: "risk_level",
        label: "风险偏好",
        values: &[
            ("conservative", "保守"),
            ("moderate", "稳健"),
            ("growth", "成长"),
            ("aggressive", "激进"),
        ],
    },
    TextField {
        section: "investment_preference",
        key: "horizon",
        label: "投资期限",
        values: &[
            ("intraday", "日内"),
            ("days", "数天"),
            ("months", "数月"),
            ("years", "数年"),
        ],
    },
    TextField {
        section: "investment_preference",
        key: "investor_type",
        label: "投资者类型",
        values: &[
            ("individual", "个人投资者"),
            ("professional", "专业投资者"),
            ("student", "学生"),
        ],
    },
    TextField {
        section: "investment_preference",
        key: "experience",
        label: "投资经验",
        values: &[
            ("under_1y", "不足 1 年"),
            ("1_3y", "1–3 年"),
            ("3_10y", "3–10 年"),
            ("over_10y", "10 年以上"),
        ],
    },
];

const LIST_FIELDS: &[ListField] = &[
    ListField {
        section: "investment_preference",
        key: "markets",
        label: "关注市场",
        values: &[
            ("us", "美股"),
            ("hk", "港股"),
            ("cn", "A 股"),
            ("jp", "日本"),
            ("eu", "欧洲"),
        ],
        split_commas: false,
    },
    ListField {
        section: "investment_preference",
        key: "asset_classes",
        label: "交易品种",
        values: &[
            ("stock", "股票"),
            ("etf", "ETF"),
            ("index", "指数"),
            ("option", "期权"),
            ("future", "期货"),
            ("bond", "债券"),
            ("fund", "基金"),
            ("forex", "外汇"),
            ("crypto", "加密货币"),
            ("commodity", "商品"),
        ],
        split_commas: false,
    },
    ListField {
        section: "investment_preference",
        key: "help_with",
        label: "希望协助",
        values: &[
            ("ideas", "投资想法"),
            ("research", "研究"),
            ("portfolio", "组合"),
            ("news", "新闻"),
            ("trading", "交易"),
            ("learning", "学习"),
        ],
        split_commas: false,
    },
    ListField {
        section: "investment_preference",
        key: "approaches",
        label: "分析方法",
        values: &[
            ("fundamental", "基本面"),
            ("macro", "宏观"),
            ("quantitative", "量化"),
            ("technical", "技术面"),
            ("event_driven", "事件驱动"),
        ],
        split_commas: false,
    },
    ListField {
        section: "investment_preference",
        key: "styles",
        label: "投资风格",
        values: &[
            ("growth", "成长"),
            ("value", "价值"),
            ("income", "收益"),
            ("trading", "交易"),
            ("index", "指数"),
        ],
        split_commas: false,
    },
    ListField {
        section: "investment_preference",
        key: "sectors",
        label: "关注板块",
        values: &[
            ("technology", "科技"),
            ("semiconductors", "半导体"),
            ("healthcare", "医疗"),
            ("financials", "金融"),
            ("energy", "能源"),
            ("consumer", "消费"),
            ("industrials", "工业"),
            ("real_estate", "房地产"),
            ("utilities", "公用事业"),
            ("materials", "材料"),
        ],
        split_commas: true,
    },
    ListField {
        section: "investment_preference",
        key: "brokerages",
        label: "券商",
        values: &[
            ("fidelity", "富达"),
            ("schwab", "嘉信"),
            ("vanguard", "先锋"),
            ("etrade", "E*TRADE"),
            ("robinhood", "Robinhood"),
            ("ibkr", "盈透"),
            ("webull", "微牛"),
            ("moomoo", "moomoo"),
            ("futu", "富途"),
            ("tiger", "老虎"),
            ("longbridge", "长桥"),
            ("tastytrade", "tastytrade"),
            ("other", "其他"),
            ("none", "暂无"),
        ],
        split_commas: false,
    },
];

const RESEARCH_DEPTHS: &[(&str, &str)] = &[
    ("light", "轻量：先给直接答案"),
    ("adaptive", "自适应：先直接回答，需要时再深入"),
    ("thorough", "深度：每个回答前先充分研究"),
];

const PROACTIVITY: &[(&str, &str)] = &[
    ("proactive", "主动：可以主动发起"),
    ("when_needed", "需要时：只在确有价值时打扰"),
    ("on_request", "按需：只在被问到时回答"),
];

/// `agent_preference` 里已经由专门行渲染、不再当"用户补充说明"重复注入的键。
const AGENT_STEER_KEYS: &[&str] = &[
    "research_depth",
    "proactivity",
    "output_format",
    "deliverable",
];

/// 渲染用户投资画像小节；`None` = 用户没有设置任何画像/回答偏好。
///
/// 纯函数：同样的 `payload` 永远返回同样的字节。
#[must_use]
pub fn render(payload: &Value) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();

    for field in TEXT_FIELDS {
        if let Some(raw) = text_at(payload, field.section, field.key) {
            let value = label_for(field.values, &raw);
            lines.push(format!("- {}：{value}", field.label));
        }
    }
    for field in LIST_FIELDS {
        let mut values = values_at(payload, field.section, field.key);
        if field.split_commas {
            values = values
                .into_iter()
                .flat_map(|value| {
                    value
                        .split(',')
                        .map(|part| part.trim().to_owned())
                        .collect::<Vec<_>>()
                })
                .filter(|part| !part.is_empty())
                .collect();
        }
        let values = dedupe(values)
            .into_iter()
            .take(MAX_LIST_ITEMS)
            .map(|value| label_for(field.values, &value))
            .collect::<Vec<_>>();
        if !values.is_empty() {
            lines.push(format!("- {}：{}", field.label, values.join("、")));
        }
    }

    if let Some(depth) = text_at(payload, "agent_preference", "research_depth") {
        lines.push(format!(
            "- 研究深度：{}",
            label_for(RESEARCH_DEPTHS, &depth)
        ));
    }
    if let Some(format) = output_format(payload) {
        lines.push(format!("- 回答形式：{format}"));
    }
    if let Some(proactivity) = text_at(payload, "agent_preference", "proactivity") {
        lines.push(format!(
            "- 主动联系：{}",
            label_for(PROACTIVITY, &proactivity)
        ));
    }

    for line in instructions(payload) {
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(HEADER.len() + NOTE.len() + 32 * lines.len());
    out.push_str(HEADER);
    out.push('\n');
    out.push_str(NOTE);
    out.push('\n');
    for line in lines {
        out.push_str(&line);
        out.push('\n');
    }
    Some(out)
}

/// `agent_preference.output_format`：可能是新排序（数组），也可能是旧字符串。
///
/// 读法与前端 `readOutputFormats` 一致：数组取第一个能识别的项；旧
/// `deliverable` 只在 `output_format` 不能识别时兜底。
fn output_format(payload: &Value) -> Option<String> {
    let agent = section(payload, "agent_preference")?;
    let stored = agent.get("output_format");
    let from_stored = match stored {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .find_map(format_label),
        Some(Value::String(raw)) => format_label(raw),
        _ => None,
    };
    if from_stored.is_some() {
        return from_stored.map(str::to_owned);
    }
    match agent.get("deliverable").and_then(Value::as_str) {
        Some("visual") => Some("图表 / 可视化".to_owned()),
        Some("text") => Some("对话文本".to_owned()),
        _ => None,
    }
}

fn format_label(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "visual" | "html" => Some("图表 / 可视化"),
        "markdown" => Some("Markdown 报告"),
        "text" => Some("对话文本"),
        _ => None,
    }
}

/// `agent_preference` 里用户自己写的补充说明（设置页的 "Instructions" 组）。
///
/// 只收标量或字符串数组，键按字典序，条数/长度都有上限：这是给模型的偏好
/// 补充，不是把整个 JSON 塞进提示词。
fn instructions(payload: &Value) -> Vec<String> {
    let Some(agent) = section(payload, "agent_preference") else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = agent.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter(|key| !AGENT_STEER_KEYS.contains(&key.as_str()))
        .filter_map(|key| {
            let value = agent.get(key)?;
            let label = non_empty(&clean(key, 40))?;
            instruction_text(value).map(|text| format!("- 补充说明（{label}）：{text}"))
        })
        .take(MAX_INSTRUCTIONS)
        .collect()
}

fn instruction_text(value: &Value) -> Option<String> {
    match value {
        Value::String(raw) => non_empty(&clean(raw, MAX_INSTRUCTION)),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|item| clean(item, MAX_FREE_TEXT))
                .filter(|item| !item.is_empty())
                .collect();
            non_empty(&parts.join("、"))
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null | Value::Object(_) => None,
    }
}

fn text_at(payload: &Value, section_name: &str, key: &str) -> Option<String> {
    let value = section(payload, section_name)?.get(key)?;
    scalar_text(value)
}

fn values_at(payload: &Value, section_name: &str, key: &str) -> Vec<String> {
    let Some(value) = section(payload, section_name).and_then(|section| section.get(key)) else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items.iter().filter_map(scalar_text).collect(),
        Value::String(_) => scalar_text(value).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn section<'a>(payload: &'a Value, name: &str) -> Option<&'a Map<String, Value>> {
    payload.get(name).and_then(Value::as_object)
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(raw) => non_empty(&clean(raw, MAX_FREE_TEXT)),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// 已知取值 → 中文标签；未知值保留用户原文（折叠空白 + 截断）。
fn label_for(values: &[(&str, &str)], raw: &str) -> String {
    let folded = raw.trim().to_ascii_lowercase();
    values.iter().find(|(key, _)| *key == folded).map_or_else(
        || clean(raw, MAX_FREE_TEXT),
        |(_, label)| (*label).to_owned(),
    )
}

/// 折叠空白、去掉控制字符、截断到 `max` 个字符。
fn clean(raw: &str, max: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max));
    let mut chars = 0;
    let mut last_space = false;
    for ch in raw.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch.is_whitespace() {
            if !out.is_empty() && !last_space {
                out.push(' ');
                last_space = true;
                chars += 1;
            }
        } else {
            out.push(ch);
            last_space = false;
            chars += 1;
        }
        if chars >= max {
            break;
        }
    }
    out.trim().to_owned()
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

/// 保序去重（列表的顺序有含义，不能排序）。
fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn empty_preferences_render_nothing() {
        assert!(render(&json!({})).is_none());
        // 只有别的设置（主题 / 模型偏好）时也不注入空小节。
        assert!(
            render(&json!({
                "theme": "dark",
                "model_preference": { "preferred_model": "x" },
                "other_preference": { "voice_input_enabled": true }
            }))
            .is_none()
        );
    }

    #[test]
    fn set_fields_are_rendered_with_fixed_order_and_labels() {
        let text = render(&json!({
            "risk_preference": { "risk_level": "growth" },
            "investment_preference": {
                "horizon": "months",
                "markets": ["us", "hk"],
                "styles": ["value"],
                "sectors": ["semiconductors", "我的自选"]
            },
            "agent_preference": {
                "research_depth": "adaptive",
                "output_format": ["markdown", "text", "visual"],
                "proactivity": "when_needed"
            }
        }))
        .expect("有设置就有小节");
        assert!(text.starts_with(HEADER));
        assert!(text.contains("- 风险偏好：成长"), "{text}");
        assert!(text.contains("- 关注市场：美股、港股"), "{text}");
        assert!(text.contains("- 投资风格：价值"), "{text}");
        assert!(text.contains("- 关注板块：半导体、我的自选"), "{text}");
        assert!(text.contains("- 研究深度：自适应"), "{text}");
        assert!(text.contains("- 回答形式：Markdown 报告"), "{text}");
        assert!(text.contains("- 主动联系：需要时"), "{text}");
        // 固定顺序：风险在期限前；期限在投资者类型前。
        let risk = text.find("风险偏好").unwrap();
        let horizon = text.find("投资期限").unwrap();
        assert!(risk < horizon);
    }

    #[test]
    fn same_payload_renders_the_same_bytes() {
        let payload = json!({
            "investment_preference": { "markets": ["us", "cn"], "approaches": ["macro"] },
            "agent_preference": { "research_depth": "light", "proactivity": "on_request" }
        });
        let first = render(&payload).expect("有设置");
        let second = render(&payload).expect("有设置");
        assert_eq!(first, second, "同输入必须逐字节相同（前缀缓存）");
    }

    #[test]
    fn legacy_shapes_are_read() {
        // 旧版 output_format 是字符串（html / markdown），deliverable 是旧键。
        let html = render(&json!({"agent_preference": {"output_format": "html"}})).unwrap();
        assert!(html.contains("图表 / 可视化"), "{html}");
        let deliverable = render(&json!({"agent_preference": {"deliverable": "text"}})).unwrap();
        assert!(deliverable.contains("对话文本"), "{deliverable}");
        // sectors 旧版是逗号分隔的字符串。
        let sectors =
            render(&json!({"investment_preference": {"sectors": "Value, 能源"}})).unwrap();
        assert!(sectors.contains("Value、能源"), "{sectors}");
    }

    #[test]
    fn free_text_is_folded_and_bounded() {
        let long = "科".repeat(200);
        let text = render(&json!({
            "investment_preference": { "sectors": [long, "  line\n\tbreak  "] }
        }))
        .unwrap();
        let line = text.lines().find(|line| line.contains("关注板块")).unwrap();
        assert!(!line.contains('\n') && !line.contains('\t'), "{line}");
        assert!(line.contains("line break"), "{line}");
        let sector = line
            .trim_start_matches("- 关注板块：")
            .split('、')
            .next()
            .unwrap();
        assert_eq!(sector.chars().count(), MAX_FREE_TEXT, "长文本要截断");
    }

    #[test]
    fn unset_fields_are_not_rendered() {
        let text = render(&json!({
            "risk_preference": { "risk_level": "moderate" }
        }))
        .unwrap();
        assert!(text.contains("风险偏好"));
        for absent in ["投资期限", "关注市场", "研究深度", "回答形式", "券商"] {
            assert!(!text.contains(absent), "没设置的 {absent} 不能出现");
        }
    }

    #[test]
    fn custom_agent_instructions_are_kept_but_steers_are_not_duplicated() {
        let text = render(&json!({
            "agent_preference": {
                "research_depth": "thorough",
                "note": "我只看长期",
                "watch": ["半导体", "能源"]
            }
        }))
        .unwrap();
        assert!(text.contains("- 补充说明（note）：我只看长期"), "{text}");
        assert!(text.contains("- 补充说明（watch）：半导体、能源"), "{text}");
        assert_eq!(
            text.matches("研究深度").count(),
            1,
            "已专门渲染的键不能重复进补充说明"
        );
    }
}

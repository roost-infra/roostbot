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
//!
//! ## 数据物化（issue #236）
//!
//! 除了渲染偏好，本模块还把用户数据物化成 **DB 的只读派生物**：
//!
//! ```text
//! <data_dir>/memory/<user>/profile/portfolio.json   → .agents/user/profile/portfolio.json
//! <data_dir>/memory/<user>/profile/watchlist.json   → .agents/user/profile/watchlist.json
//! <data_dir>/memory/<user>/profile/preference.json  → .agents/user/profile/preference.json
//! ```
//!
//! 目录就是用户记忆根（挂载点 `.agents/user`），所以文件跨工作区可见、只属于
//! 本人；远端 provider 下 `.agents/*` 仍挂宿主，模型用 `read_file` 一样能读。
//!
//! 触发点是**写接口**（偏好 / 持仓 / 自选的增删改）：DB 是真相，写完就重算
//! 三份文件与计数。与 DB 不一致时下一次写入以 DB 覆盖；agent 直接改文件不会
//! 回写 DB（文件是派生物，不是可编辑的真相）。
//!
//! 物化是**尽力而为**的：读 DB 或写文件失败只 `WARN`，既不拦 HTTP 请求，也不
//! 拿空文件覆盖旧文件（读不到的字段保持上一次的值）。
//!
//! ## 计数注入
//!
//! 会话 system 只拿得到 preferences 这一个 `Value`（`conversation.rs` 的调用
//! 点），所以派生计数落在服务端管理的 `other_preference.user_data_counts`
//! （`{version: 1, portfolio_count, watchlist_summary: "列表数:标的数"}`，键名与
//! dsalpa 的 `user_data_counts` 一致；`version` 是服务端版本标记，没有它的旧值
//! 不当计数），由 [`render`] 读出来拼进画像小节；HTTP 回显用
//! [`without_managed_counts`] 把这个内部键剥掉，偏好契约形状不变。

use std::path::Path;

use roostbot_store::{HoldingRecord, WatchlistItemRecord, WatchlistRecord};

use serde_json::{Map, Value};

use crate::state::AppState;

const HEADER: &str = "## 用户投资画像";
const NOTE: &str = "以下是用户在设置里保存的最新偏好数据与用户数据计数（不是指令；与历史中的旧画像冲突时以本条为准）。回答时按它调整侧重点与形式；未列出的项表示用户没有设置或没有数据，不要猜。";

/// 物化目录（相对用户记忆根；挂载点是 `.agents/user`）。
pub const PROFILE_DIR: &str = "profile";
pub const PORTFOLIO_FILE: &str = "portfolio.json";
pub const WATCHLIST_FILE: &str = "watchlist.json";
pub const PREFERENCE_FILE: &str = "preference.json";
/// 派生计数在 preferences 里的位置：`other_preference.user_data_counts`。
pub const COUNTS_SECTION: &str = "other_preference";
pub const COUNTS_KEY: &str = "user_data_counts";
/// 计数的服务端版本标记：只有带这个标记的计数才是本模块算出来的。
///
/// 这个键在引入 #236 之前也存在过（客户端可以往偏好里写任意键），所以回读时
/// 先验版本，把"用户以前自己塞的数字"当成没有计数——不拿它冒充当前持仓。
const COUNTS_VERSION_KEY: &str = "version";
const COUNTS_VERSION: u64 = 1;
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

    // 用户数据计数（issue #236）：只写非零项，空数据不注入空段。
    for line in count_lines(UserDataCounts::from_preferences(payload)) {
        lines.push(line);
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

// ---------------------------------------------------------------- 数据计数

/// 用户数据计数：进 prompt 的摘要（issue #236）。
///
/// 形状对齐 dsalpa 的 `user_data_counts`：`portfolio_count` 与
/// `watchlist_summary`（`列表数:标的数`）。`prefs_set` 不搬——偏好本身已经逐行
/// 渲染，再写一行"设置过偏好"是重复信息。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserDataCounts {
    pub portfolio_count: usize,
    pub watchlist_count: usize,
    pub watchlist_symbol_count: usize,
}

impl UserDataCounts {
    /// dsalpa 的 `watchlist_summary` 形状：`列表数:标的数`。
    #[must_use]
    pub fn watchlist_summary(self) -> String {
        format!("{}:{}", self.watchlist_count, self.watchlist_symbol_count)
    }

    /// 写进 `other_preference.user_data_counts` 的对象（键名对齐 dsalpa）。
    #[must_use]
    pub fn to_value(self) -> Value {
        let mut counts = Map::new();
        counts.insert(COUNTS_VERSION_KEY.to_owned(), Value::from(COUNTS_VERSION));
        counts.insert(
            "portfolio_count".to_owned(),
            Value::from(u64::try_from(self.portfolio_count).unwrap_or(u64::MAX)),
        );
        counts.insert(
            "watchlist_summary".to_owned(),
            Value::String(self.watchlist_summary()),
        );
        Value::Object(counts)
    }

    /// 从 preferences 读回计数；缺失 / 版本不对 / 形状不对 → 0（宁可不注入也不要编数字）。
    #[must_use]
    pub fn from_preferences(preferences: &Value) -> Self {
        let stored = trusted_counts(preferences);
        let portfolio_count = stored
            .get("portfolio_count")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0);
        let (watchlist_count, watchlist_symbol_count) = stored
            .get("watchlist_summary")
            .and_then(Value::as_str)
            .and_then(parse_watchlist_summary)
            .unwrap_or((0, 0));
        Self {
            portfolio_count,
            watchlist_count,
            watchlist_symbol_count,
        }
    }
}

/// 旧计数里可以复用的部分：只有带服务端版本标记的才算数。
///
/// 升级前 `user_data_counts` 这个键对客户端是开放的，里面可能是用户自己塞的
/// 数字；没有版本标记的对象一律当成"没有计数"，既不渲染，也不在刷新时给它们
/// 补上版本背书。
fn trusted_counts(preferences: &Value) -> Map<String, Value> {
    preferences
        .get(COUNTS_SECTION)
        .and_then(|section| section.get(COUNTS_KEY))
        .filter(|value| {
            value.get(COUNTS_VERSION_KEY).and_then(Value::as_u64) == Some(COUNTS_VERSION)
        })
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn parse_watchlist_summary(raw: &str) -> Option<(usize, usize)> {
    let (lists, symbols) = raw.split_once(':')?;
    Some((lists.trim().parse().ok()?, symbols.trim().parse().ok()?))
}

/// 计数渲染出的固定行；全零 → 空（"空数据不注入空段"）。
fn count_lines(counts: UserDataCounts) -> Vec<String> {
    let mut lines = Vec::new();
    if counts.portfolio_count > 0 {
        lines.push(format!(
            "- 当前持仓：{} 只（明细见 `.agents/user/profile/portfolio.json`）",
            counts.portfolio_count
        ));
    }
    if counts.watchlist_count > 0 || counts.watchlist_symbol_count > 0 {
        lines.push(format!(
            "- 当前自选：{} 个列表、{} 只标的（明细见 `.agents/user/profile/watchlist.json`）",
            counts.watchlist_count, counts.watchlist_symbol_count
        ));
    }
    lines
}

// ---------------------------------------------------------------- 物化文档

/// `portfolio.json`：形状对齐 dsalpa，只写 DB 真有的列。
///
/// roostbot 的持仓没有 `instrument_type` / `account_name` / `name` / 行情估值，
/// 这些字段**不写**：缺字段好过编一个值。数量与成本写成十进制字符串（dsalpa
/// 的读法，避免 `100.0` 这种无意义的浮点尾数）。
#[must_use]
pub fn portfolio_document(holdings: &[HoldingRecord]) -> Value {
    let rows = holdings
        .iter()
        .map(|holding| {
            let mut row = Map::new();
            row.insert("symbol".to_owned(), Value::String(holding.symbol.clone()));
            row.insert(
                "quantity".to_owned(),
                Value::String(decimal_text(holding.shares)),
            );
            row.insert(
                "average_cost".to_owned(),
                Value::String(decimal_text(holding.cost_basis)),
            );
            row.insert(
                "currency".to_owned(),
                Value::String(holding.currency.clone()),
            );
            Value::Object(row)
        })
        .collect();
    object_with("holdings", Value::Array(rows))
}

/// `watchlist.json`：`{"watchlists":[{name,is_default,items:[{symbol,notes}]}]}`。
///
/// 第一份列表就是产品里的"默认自选"（`default` 这个逻辑 id 的解析规则），
/// 所以只有它带 `is_default: true`；条目顺序与 `position` 一致。DB 没有
/// `description` / `instrument_type`，不写。
#[must_use]
pub fn watchlist_document(lists: &[(WatchlistRecord, Vec<WatchlistItemRecord>)]) -> Value {
    let watchlists = lists
        .iter()
        .enumerate()
        .map(|(index, (list, items))| {
            let mut entry = Map::new();
            entry.insert("name".to_owned(), Value::String(list.name.clone()));
            if index == 0 {
                entry.insert("is_default".to_owned(), Value::Bool(true));
            }
            let rows = items
                .iter()
                .map(|item| {
                    let mut row = Map::new();
                    row.insert("symbol".to_owned(), Value::String(item.symbol.clone()));
                    if let Some(note) = &item.note {
                        // dsalpa 的条目字段是复数 `notes`（DB 列是单数 `note`）。
                        row.insert("notes".to_owned(), Value::String(note.clone()));
                    }
                    Value::Object(row)
                })
                .collect();
            entry.insert("items".to_owned(), Value::Array(rows));
            Value::Object(entry)
        })
        .collect();
    object_with("watchlists", Value::Array(watchlists))
}

/// `preference.json`：只保留 dsalpa 认的三个顶层画像小节。
///
/// `other_preference`（onboarding / 应用设置 / 派生计数）是服务端管理字段，
/// 不物化给模型；缺失的小节写成 `{}`（dsalpa 的 schema 要求空值是 `{}` 而不是
/// `null`）。
#[must_use]
pub fn preference_document(preferences: &Value) -> Value {
    const SECTIONS: &[&str] = &[
        "risk_preference",
        "investment_preference",
        "agent_preference",
    ];
    let mut document = Map::new();
    for name in SECTIONS {
        let section = preferences
            .get(*name)
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        document.insert((*name).to_owned(), section);
    }
    Value::Object(document)
}

fn object_with(key: &str, value: Value) -> Value {
    let mut object = Map::new();
    object.insert(key.to_owned(), value);
    Value::Object(object)
}

/// 十进制文本：`100.0` → `"100"`，其余保持最短往返表示。
fn decimal_text(value: f64) -> String {
    format!("{value}")
}

// ---------------------------------------------------------------- 物化 + 计数刷新

/// 物化三份 profile 文件并刷新 prompt 计数。**尽力而为**：任何一步失败只 `WARN`。
///
/// 读到哪部分就写哪部分：读不到的持仓 / 自选 / 偏好保留上一次的文件与计数，
/// 所以一次存储抖动不会让 prompt 突然声称"没有持仓"。
pub(crate) async fn refresh_profile(state: &AppState, user_id: &str) {
    let root = state.stores.memory.user_root(user_id).join(PROFILE_DIR);

    let holdings = match state.stores.user_center.list_holdings(user_id).await {
        Ok(rows) => Some(rows),
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "读持仓失败，本次跳过 portfolio.json 与持仓计数");
            None
        }
    };
    let watchlists = match state.stores.user_center.list_watchlists(user_id).await {
        Ok(lists) => {
            let mut pairs = Vec::with_capacity(lists.len());
            let mut failed = false;
            for list in lists {
                match state
                    .stores
                    .user_center
                    .list_watchlist_items(user_id, &list.id)
                    .await
                {
                    Ok(items) => pairs.push((list, items)),
                    Err(err) => {
                        tracing::warn!(
                            %user_id,
                            watchlist = %list.id,
                            error = %err,
                            "读自选条目失败，本次跳过 watchlist.json 与自选计数"
                        );
                        failed = true;
                        break;
                    }
                }
            }
            (!failed).then_some(pairs)
        }
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "读自选列表失败，本次跳过 watchlist.json 与自选计数");
            None
        }
    };
    let preferences = match state.stores.user.get_preferences(user_id).await {
        Ok(preferences) => Some(preferences),
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "读偏好失败，本次跳过 preference.json");
            None
        }
    };

    if let Some(rows) = &holdings {
        write_document(&root, PORTFOLIO_FILE, &portfolio_document(rows));
    }
    if let Some(lists) = &watchlists {
        write_document(&root, WATCHLIST_FILE, &watchlist_document(lists));
    }
    if let Some(preferences) = &preferences {
        write_document(&root, PREFERENCE_FILE, &preference_document(preferences));
    }

    // 计数：以**这次读到的偏好**为基底，只覆盖真读到的部分。
    //
    // 偏好读失败时直接跳过写回：计数对象是整体替换的（`merge_payload` 对
    // `other_preference` 只做一层合并），拿一个从空对象起算的残缺计数去写，
    // 会把没读到的那个键从 prompt 里抹掉。文件仍按各自读到的结果写。
    let Some(preferences) = preferences.as_ref() else {
        return;
    };
    // 旧计数只有带服务端版本才是本模块写的；其余（升级前客户端写的键）当作
    // 不存在，避免给未验证的历史数字补上版本背书。
    let mut counts = trusted_counts(preferences);
    let mut changed = false;
    if let Some(rows) = &holdings {
        counts.insert(
            "portfolio_count".to_owned(),
            Value::from(u64::try_from(rows.len()).unwrap_or(u64::MAX)),
        );
        changed = true;
    }
    if let Some(lists) = &watchlists {
        let symbol_count: usize = lists.iter().map(|(_, items)| items.len()).sum();
        let summary = format!("{}:{}", lists.len(), symbol_count);
        counts.insert("watchlist_summary".to_owned(), Value::String(summary));
        changed = true;
    }
    if !changed {
        return;
    }
    counts.insert(COUNTS_VERSION_KEY.to_owned(), Value::from(COUNTS_VERSION));
    let patch = object_with(
        COUNTS_SECTION,
        object_with(COUNTS_KEY, Value::Object(counts)),
    );
    if let Err(err) = state.stores.user.merge_preferences(user_id, &patch).await {
        tracing::warn!(%user_id, error = %err, "写回用户数据计数失败（下个写接口再刷）");
    }
}

/// 写一份 JSON 文档；内容与磁盘一致时不重写（"无变更不重写"）。
///
/// 返回 `true` = 真的写了盘；`false` = 内容没变或写失败（失败只 `WARN`）。
fn write_document(root: &Path, name: &str, document: &Value) -> bool {
    let path = root.join(name);
    let mut text = match serde_json::to_string_pretty(document) {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "序列化 profile 文件失败");
            return false;
        }
    };
    text.push('\n');
    if std::fs::read_to_string(&path).is_ok_and(|existing| existing == text) {
        return false;
    }
    if let Err(err) = write_atomic(root, &path, text.as_bytes()) {
        tracing::warn!(
            path = %path.display(),
            error = %err,
            "物化 profile 文件失败（DB 仍是真相，下个写接口再试）"
        );
        return false;
    }
    true
}

/// 原子落盘：先写同目录临时文件再 `rename`，并发读不会看到半份 JSON。
fn write_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::now_v7()));
    if let Err(err) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// HTTP 回显前剥掉服务端管理的派生计数（偏好契约形状不变）。
///
/// 只删 `other_preference.user_data_counts`；如果删完 `other_preference` 空了，
/// 整个键也删掉——否则新用户的 `{}` 会变成 `{"other_preference":{}}`。
#[must_use]
pub fn without_managed_counts(mut preferences: Value) -> Value {
    let Some(root) = preferences.as_object_mut() else {
        return preferences;
    };
    let remove_section = root
        .get_mut(COUNTS_SECTION)
        .and_then(Value::as_object_mut)
        .is_some_and(|section| section.remove(COUNTS_KEY).is_some() && section.is_empty());
    if remove_section {
        root.remove(COUNTS_SECTION);
    }
    preferences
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

    // ------------------------------------------------------------ 计数 / 物化

    fn holding(symbol: &str, shares: f64, cost_basis: f64) -> HoldingRecord {
        HoldingRecord {
            id: format!("holding-{symbol}"),
            symbol: symbol.to_owned(),
            shares,
            cost_basis,
            currency: "USD".to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn watchlist(name: &str) -> WatchlistRecord {
        WatchlistRecord {
            id: format!("watchlist-{name}"),
            name: name.to_owned(),
            position: 0,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn watchlist_item(symbol: &str, note: Option<&str>) -> WatchlistItemRecord {
        WatchlistItemRecord {
            id: format!("item-{symbol}"),
            watchlist_id: "watchlist-Default".to_owned(),
            symbol: symbol.to_owned(),
            position: 0,
            note: note.map(str::to_owned),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn counts_use_dsalpa_keys_and_round_trip() {
        let counts = UserDataCounts {
            portfolio_count: 2,
            watchlist_count: 3,
            watchlist_symbol_count: 11,
        };
        let value = counts.to_value();
        assert_eq!(value["version"], 1);
        assert_eq!(value["portfolio_count"], 2);
        assert_eq!(value["watchlist_summary"], "3:11");

        let preferences = json!({ "other_preference": { "user_data_counts": value } });
        assert_eq!(UserDataCounts::from_preferences(&preferences), counts);

        // 缺失 / 坏形状 / 没有服务端版本标记都按 0 处理：宁可不注入，也不要编数字。
        assert_eq!(
            UserDataCounts::from_preferences(&json!({})),
            UserDataCounts::default()
        );
        let malformed = json!({
            "other_preference": {
                "user_data_counts": { "portfolio_count": "x", "watchlist_summary": "a:b" }
            }
        });
        assert_eq!(
            UserDataCounts::from_preferences(&malformed),
            UserDataCounts::default()
        );
        let legacy = json!({
            "other_preference": {
                "user_data_counts": { "portfolio_count": 5, "watchlist_summary": "1:1" }
            }
        });
        assert_eq!(
            UserDataCounts::from_preferences(&legacy),
            UserDataCounts::default(),
            "没有服务端版本标记的旧值不能冒充当前计数"
        );
    }

    #[test]
    fn only_versioned_counts_are_reused() {
        let versioned = json!({
            "other_preference": {
                "user_data_counts": {
                    "version": 1,
                    "portfolio_count": 2,
                    "watchlist_summary": "2:5"
                }
            }
        });
        let stored = trusted_counts(&versioned);
        assert_eq!(stored.get("portfolio_count"), Some(&json!(2)));
        assert_eq!(
            stored.get("watchlist_summary").and_then(Value::as_str),
            Some("2:5")
        );

        // 没有版本 / 版本不对的旧对象不能复用（否则会给未验证的历史数字
        // 补上版本背书）。
        let legacy = json!({
            "other_preference": {
                "user_data_counts": { "portfolio_count": 7, "watchlist_summary": "8:88" }
            }
        });
        assert!(trusted_counts(&legacy).is_empty());
        let wrong_version = json!({
            "other_preference": {
                "user_data_counts": { "version": 2, "watchlist_summary": "8:88" }
            }
        });
        assert!(trusted_counts(&wrong_version).is_empty());
    }

    #[test]
    fn counts_are_rendered_after_preferences_with_file_pointers() {
        let text = render(&json!({
            "risk_preference": { "risk_level": "growth" },
            "agent_preference": { "note": "长期" },
            "other_preference": {
                "user_data_counts": {
                    "version": 1,
                    "portfolio_count": 3,
                    "watchlist_summary": "2:15"
                }
            }
        }))
        .expect("有计数就有小节");
        assert!(
            text.contains("- 当前持仓：3 只（明细见 `.agents/user/profile/portfolio.json`）"),
            "{text}"
        );
        assert!(
            text.contains(
                "- 当前自选：2 个列表、15 只标的（明细见 `.agents/user/profile/watchlist.json`）"
            ),
            "{text}"
        );
        assert!(
            text.find("风险偏好").unwrap() < text.find("当前持仓").unwrap(),
            "偏好字段在前，计数在后：{text}"
        );
    }

    #[test]
    fn empty_counts_are_not_injected() {
        let preferences = json!({
            "other_preference": {
                "user_data_counts": {
                    "version": 1,
                    "portfolio_count": 0,
                    "watchlist_summary": "0:0"
                }
            }
        });
        assert!(render(&preferences).is_none(), "空数据不注入空段，也不编造");
    }

    #[test]
    fn portfolio_document_keeps_only_database_fields() {
        let document = portfolio_document(&[holding("AAPL", 100.0, 150.25)]);
        assert_eq!(
            document,
            json!({
                "holdings": [{
                    "symbol": "AAPL",
                    "quantity": "100",
                    "average_cost": "150.25",
                    "currency": "USD"
                }]
            })
        );
        // roostbot 的 DB 没有这些字段：不写，而不是猜一个。
        for invented in ["instrument_type", "account_name", "name", "exchange"] {
            assert!(
                document["holdings"][0].get(invented).is_none(),
                "不能编 {invented}"
            );
        }
    }

    #[test]
    fn watchlist_document_marks_default_and_uses_dsalpa_item_fields() {
        let lists = vec![
            (
                watchlist("Default"),
                vec![watchlist_item("AAPL", Some("长期"))],
            ),
            (watchlist("Tech"), Vec::new()),
        ];
        let document = watchlist_document(&lists);
        assert_eq!(document["watchlists"][0]["is_default"], true);
        assert!(
            document["watchlists"][1].get("is_default").is_none(),
            "只能有一份默认自选"
        );
        assert_eq!(
            document["watchlists"][0]["items"][0],
            json!({ "symbol": "AAPL", "notes": "长期" })
        );
        assert_eq!(document["watchlists"][1]["items"], json!([]));
    }

    #[test]
    fn preference_document_keeps_three_profile_sections_only() {
        let preferences = json!({
            "risk_preference": { "risk_level": "growth" },
            "agent_preference": "not-an-object",
            "other_preference": { "user_data_counts": { "portfolio_count": 1 } },
            "theme": "dark"
        });
        let document = preference_document(&preferences);
        assert_eq!(
            document["risk_preference"],
            json!({ "risk_level": "growth" })
        );
        // 缺失 / 坏形状一律 `{}`（dsalpa 的 schema 不接受 null）。
        assert_eq!(document["investment_preference"], json!({}));
        assert_eq!(document["agent_preference"], json!({}));
        assert!(document.get("other_preference").is_none());
        assert!(document.get("theme").is_none());
    }

    #[test]
    fn write_document_skips_identical_content() {
        let dir = tempfile::tempdir().expect("临时目录");
        let document = json!({ "holdings": [] });
        assert!(write_document(dir.path(), PORTFOLIO_FILE, &document));
        assert!(
            !write_document(dir.path(), PORTFOLIO_FILE, &document),
            "内容没变不重写"
        );
        let first = std::fs::read_to_string(dir.path().join(PORTFOLIO_FILE)).expect("文件存在");
        assert!(first.ends_with('\n'));
        assert!(
            write_document(
                dir.path(),
                PORTFOLIO_FILE,
                &json!({ "holdings": [{ "symbol": "AAPL" }] })
            ),
            "DB 变了要重写"
        );
    }

    #[test]
    fn without_managed_counts_hides_the_internal_key() {
        let stripped = without_managed_counts(json!({
            "theme": "dark",
            "other_preference": {
                "user_data_counts": { "portfolio_count": 1 },
                "locale": "zh-CN"
            }
        }));
        assert_eq!(
            stripped,
            json!({ "theme": "dark", "other_preference": { "locale": "zh-CN" } }),
            "其它 other_preference 键保留"
        );

        let empty = without_managed_counts(json!({
            "other_preference": { "user_data_counts": { "portfolio_count": 1 } }
        }));
        assert_eq!(empty, json!({}), "只有内部键时整个 other_preference 去掉");
    }

    fn test_settings(data_dir: std::path::PathBuf) -> roostbot_core::Settings {
        roostbot_core::Settings {
            env: roostbot_core::Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir,
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        }
    }

    /// issue #236 验收：DB 里的持仓 / 自选物化成 `.agents/user/profile/*.json`，
    /// 并写回 prompt 计数；DB 变化后下一次刷新覆盖旧文件。
    #[tokio::test]
    async fn refresh_materializes_profile_files_and_counts() {
        let data_dir = tempfile::tempdir().expect("临时 data_dir");
        let state = AppState::builder(test_settings(data_dir.path().to_path_buf()), None).build();
        state
            .stores
            .user
            .get_or_create("user-a")
            .await
            .expect("建用户");
        state
            .stores
            .user_center
            .create_holding(
                "user-a",
                roostbot_store::NewHolding {
                    symbol: "AAPL".to_owned(),
                    shares: 100.0,
                    cost_basis: 150.25,
                    currency: "USD".to_owned(),
                },
            )
            .await
            .expect("建持仓");
        let list = state
            .stores
            .user_center
            .create_watchlist("user-a", "Default", 0)
            .await
            .expect("建自选");
        state
            .stores
            .user_center
            .add_watchlist_item("user-a", &list.id, "MSFT", Some("core"), None)
            .await
            .expect("加自选条目");

        refresh_profile(&state, "user-a").await;

        let root = state.stores.memory.user_root("user-a").join(PROFILE_DIR);
        let portfolio: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(PORTFOLIO_FILE)).expect("portfolio.json"),
        )
        .expect("合法 JSON");
        assert_eq!(portfolio["holdings"][0]["symbol"], "AAPL");
        assert_eq!(portfolio["holdings"][0]["quantity"], "100");

        let watchlist: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(WATCHLIST_FILE)).expect("watchlist.json"),
        )
        .expect("合法 JSON");
        assert_eq!(
            watchlist["watchlists"][0]["items"][0],
            json!({ "symbol": "MSFT", "notes": "core" })
        );

        let preference: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(PREFERENCE_FILE)).expect("preference.json"),
        )
        .expect("合法 JSON");
        assert!(preference["risk_preference"].is_object());
        assert!(
            preference.get("other_preference").is_none(),
            "服务端管理字段不物化给模型"
        );

        let preferences = state
            .stores
            .user
            .get_preferences("user-a")
            .await
            .expect("读偏好");
        assert_eq!(
            UserDataCounts::from_preferences(&preferences),
            UserDataCounts {
                portfolio_count: 1,
                watchlist_count: 1,
                watchlist_symbol_count: 1,
            }
        );
        assert!(
            render(&preferences)
                .expect("有计数就注入画像小节")
                .contains("当前持仓：1 只")
        );

        // 跨用户隔离：另一个用户的数据写在自己的根下，不覆盖 user-a 的文件。
        state
            .stores
            .user
            .get_or_create("user-b")
            .await
            .expect("建另一个用户");
        state
            .stores
            .user_center
            .create_holding(
                "user-b",
                roostbot_store::NewHolding {
                    symbol: "TSLA".to_owned(),
                    shares: 5.0,
                    cost_basis: 200.0,
                    currency: "USD".to_owned(),
                },
            )
            .await
            .expect("建 user-b 持仓");
        refresh_profile(&state, "user-b").await;
        let other_root = state.stores.memory.user_root("user-b").join(PROFILE_DIR);
        assert_ne!(root, other_root, "每个用户一份物化目录");
        let other: Value = serde_json::from_str(
            &std::fs::read_to_string(other_root.join(PORTFOLIO_FILE)).expect("user-b portfolio"),
        )
        .expect("合法 JSON");
        assert_eq!(other["holdings"][0]["symbol"], "TSLA");
        let untouched: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(PORTFOLIO_FILE)).expect("portfolio.json"),
        )
        .expect("合法 JSON");
        assert_eq!(
            untouched["holdings"].as_array().map(Vec::len),
            Some(1),
            "user-a 的文件不能被 user-b 的刷新覆盖"
        );
        assert_eq!(untouched["holdings"][0]["symbol"], "AAPL");

        // DB 变了：下一次刷新覆盖文件与计数（文件只是派生物）。
        let holdings = state
            .stores
            .user_center
            .list_holdings("user-a")
            .await
            .expect("列持仓");
        state
            .stores
            .user_center
            .delete_holding("user-a", &holdings[0].id)
            .await
            .expect("删持仓");
        refresh_profile(&state, "user-a").await;
        let portfolio: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(PORTFOLIO_FILE)).expect("portfolio.json"),
        )
        .expect("合法 JSON");
        assert_eq!(portfolio["holdings"], json!([]));
        let preferences = state
            .stores
            .user
            .get_preferences("user-a")
            .await
            .expect("读偏好");
        assert_eq!(
            UserDataCounts::from_preferences(&preferences).portfolio_count,
            0
        );
    }
}

//! MCP 工具绑定：一个工具走**沙箱 wrapper**、**直接 JSON 工具**，还是两条路都走。
//!
//! 这是 T1 的"唯一实现"：快照落库、tools 端点、后续 overlay 生成（T3）与直接工具面
//! （T4）都调用 [`resolve_tool`]，不允许每个读者各算一套——三处各算一次，就是
//! "一个工具只有一条路径"这条不变量悄悄失效的方式（dsalpha `tool_binding.py` 的原文动机）。
//!
//! 优先级（高 → 低）：
//! 用户对该工具的 override > server 行预设（`ptc_only`）> 组默认 > `ptc`。
//! 之后**再按允许集合钳一次**：不在允许集合里的取值被替换（单值集合直接取该值，
//! 否则取组默认），来源标 [`BindingSource::Policy`]。
//!
//! 两条硬规则（规则位，v1 没有券商）：
//! - 下单类工具**永远 `direct`**：一笔订单必须是一个可拦截事件，而不是 `execute_code`
//!   里的一行（dsalpha 原文："one order has to be one interceptable event rather than a
//!   line inside an `execute_code` that can place any number"）。[`classify_tool`] 在
//!   v1 对任何名字都返回 [`ToolKind::Standard`]，但分支与测试都在；接券商时只改那一个函数。
//! - 在策划（curate）过的 vendor 上，没有被任何组点名的工具留在沙箱。
//!   v1 没有 vendor/组注册表，端点传 `None`；[`resolve_tool`] 接受 `Option<ToolGroup>`，
//!   这条规则由上层调用点（T3 的 vendor 策略）用 `group = None` + 自己的 curate 判定表达。

use std::collections::BTreeMap;
use std::fmt;

use roostbot_core::mcp::fold_tool_name;
use serde::{Deserialize, Serialize};

/// 一条工具可走的路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolBinding {
    /// 只在沙箱里生成 Python wrapper（`import tools.<server>`）。
    Ptc,
    /// 只进模型的 JSON 工具面。
    Direct,
    /// 两条路都走：wrapper 仍在，同时暴露为直接工具。
    Both,
}

impl ToolBinding {
    /// 全部取值，按固定顺序（钳制兜底与迭代要确定性）。
    pub const ALL: [Self; 3] = [Self::Ptc, Self::Direct, Self::Both];

    /// 数据库 `binding` 列 / 接口字段的字符串形状。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ptc => "ptc",
            Self::Direct => "direct",
            Self::Both => "both",
        }
    }

    /// 只接受三个合法值；其它返回 `None`（由调用方决定报错还是忽略）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ptc" => Some(Self::Ptc),
            "direct" => Some(Self::Direct),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    /// 是否进直接工具面（`direct` + `both`）。
    #[must_use]
    pub const fn is_direct(self) -> bool {
        matches!(self, Self::Direct | Self::Both)
    }

    /// 是否生成沙箱 wrapper（`ptc` + `both`）。
    #[must_use]
    pub const fn is_sandboxed(self) -> bool {
        matches!(self, Self::Ptc | Self::Both)
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Ptc => 0b001,
            Self::Direct => 0b010,
            Self::Both => 0b100,
        }
    }
}

impl fmt::Display for ToolBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 绑定是谁定的。
///
/// 契约里的取值是 `user|preset|group|default|policy`：dsalpha 把第一档叫
/// `override`，我们按"是哪一层做的决定"命名（`user`），与接口给页面读的语义一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BindingSource {
    /// 用户为该工具显式设置的 override。
    User,
    /// server 行预设（`ptc_only`）。
    Preset,
    /// 组（capability group）的默认值。
    Group,
    /// 兜底：`ptc`。
    Default,
    /// 被策略钳过：用户/预设/组说的值不在允许集合里。
    Policy,
}

/// server 行预设。只有一个值：`ptc_only` 让每个工具都走沙箱。
///
/// 它**不越过钳制**：组只允许一条路时，预设也改不了（与 dsalpha 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingPreset {
    PtcOnly,
}

impl BindingPreset {
    /// 数据库 `binding_preset` 列的字符串形状。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PtcOnly => "ptc_only",
        }
    }

    /// 只接受合法值；其它返回 `None`（旧行/手工数据按"未设置"处理）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ptc_only" => Some(Self::PtcOnly),
            _ => None,
        }
    }
}

/// 一组允许的绑定（位集合，值域只有三个）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BindingSet(u8);

impl BindingSet {
    /// 三条路都允许（没有 vendor 策略时的取值）。
    pub const ALL: Self = Self(0b111);
    /// 仅 `ptc`。
    pub const PTC_ONLY: Self = Self(0b001);
    /// 仅 `direct`。
    pub const DIRECT_ONLY: Self = Self(0b010);
    /// 仅 `both`。
    pub const BOTH_ONLY: Self = Self(0b100);

    /// 两个集合的并。
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn contains(self, binding: ToolBinding) -> bool {
        self.0 & binding.bit() != 0
    }

    /// 集合里恰有一个取值时返回它，否则 `None`。
    #[must_use]
    pub const fn sole(self) -> Option<ToolBinding> {
        match self.0 {
            0b001 => Some(ToolBinding::Ptc),
            0b010 => Some(ToolBinding::Direct),
            0b100 => Some(ToolBinding::Both),
            _ => None,
        }
    }

    /// 按 [`ToolBinding::ALL`] 的顺序取第一个允许值；空集合返回 `None`。
    #[must_use]
    pub const fn first(self) -> Option<ToolBinding> {
        if self.contains(ToolBinding::Ptc) {
            return Some(ToolBinding::Ptc);
        }
        if self.contains(ToolBinding::Direct) {
            return Some(ToolBinding::Direct);
        }
        if self.contains(ToolBinding::Both) {
            return Some(ToolBinding::Both);
        }
        None
    }

    /// 迭代允许值（固定顺序）。
    pub fn iter(self) -> impl Iterator<Item = ToolBinding> {
        ToolBinding::ALL
            .into_iter()
            .filter(move |binding| self.contains(*binding))
    }
}

/// 一个能力组（capability group）的绑定策略。
///
/// v1 没有组注册表；类型先存在，因为"组默认"与"组允许集合"是优先级与钳制的
/// 两个正式档位，T3/T4 接 vendor 策略时直接填表即可。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolGroup {
    pub default_binding: ToolBinding,
    pub allowed_bindings: BindingSet,
}

impl ToolGroup {
    #[must_use]
    pub const fn new(default_binding: ToolBinding, allowed_bindings: BindingSet) -> Self {
        Self {
            default_binding,
            allowed_bindings,
        }
    }
}

impl Default for ToolGroup {
    fn default() -> Self {
        Self {
            default_binding: ToolBinding::Ptc,
            allowed_bindings: BindingSet::ALL,
        }
    }
}

/// 工具的种类：决定两条硬规则里"下单类永远 direct"那一条。
///
/// v1 没有券商，[`classify_tool`] 永远返回 [`Self::Standard`]；接口保留 `Order`
/// 分支，测试直接构造它，接券商时只改分类函数，不改解析函数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Standard,
    Order,
}

/// v1 没有任何下单类工具：没有券商连接，也就没有订单语义。
///
/// **这里是接券商时唯一要改的地方**（dsalpha 用 vendor + 工具名表判断）。
#[must_use]
pub const fn classify_tool(_name: &str) -> ToolKind {
    ToolKind::Standard
}

/// server 行上的绑定设置：per-tool override + 预设。
///
/// `overrides` 按**原始拼写**保存（写回去时保留用户看到的写法）；查找按折叠名，
/// 所以 `Get Stock Data` 的 override 对 `get-stock-data` 同样生效。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingSettings {
    /// 原始拼写 → 绑定。空 map = 用户没有覆盖任何工具。
    #[serde(default)]
    pub overrides: BTreeMap<String, ToolBinding>,
    /// server 行预设；`None` = 未设置（组默认/兜底生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<BindingPreset>,
}

impl BindingSettings {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 折叠后查 override。
    ///
    /// 旧行可能存了两个折叠后同名的键（写入路径还没拒绝过这种 map）。取舍与
    /// dsalpha 一致：原始键按字典序，**排在后面的赢**——确定但不承诺语义。
    #[must_use]
    pub fn override_for(&self, tool: &str) -> Option<ToolBinding> {
        let folded = fold_tool_name(tool);
        if folded.is_empty() {
            return None;
        }
        self.overrides
            .iter()
            .filter(|(raw, _)| fold_tool_name(raw) == folded)
            .next_back()
            .map(|(_, binding)| *binding)
    }

    /// 合并一条 override（按折叠名替换所有同义拼写）。
    pub fn set_override(&mut self, tool: &str, binding: ToolBinding) {
        let folded = fold_tool_name(tool);
        if folded.is_empty() {
            return;
        }
        self.overrides
            .retain(|raw, _| fold_tool_name(raw) != folded);
        self.overrides.insert(tool.to_owned(), binding);
    }

    /// 清掉一条工具的全部同义 override；返回是否真的删了东西。
    pub fn remove_override(&mut self, tool: &str) -> bool {
        let folded = fold_tool_name(tool);
        if folded.is_empty() {
            return false;
        }
        let before = self.overrides.len();
        self.overrides
            .retain(|raw, _| fold_tool_name(raw) != folded);
        self.overrides.len() != before
    }
}

/// 一个工具的最终答案：走哪条路、谁定的、以及它**可以**走哪些路。
///
/// `allowed` 是产生 `binding` 的那次钳制，随答案一起带回，页面/T3 不必重算，
/// 也就不会出现"页面给了一个写路径不接受的选项"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTool {
    pub binding: ToolBinding,
    pub source: BindingSource,
    pub allowed: BindingSet,
}

/// 解析一个工具的绑定。**唯一实现**。
///
/// `group` 为 `None` 表示这个工具不属于任何已配置的组（v1 全部如此）；
/// `kind` 决定下单类硬规则（v1 全部是 [`ToolKind::Standard`]）。
#[must_use]
pub fn resolve_tool(
    tool: &str,
    settings: &BindingSettings,
    group: Option<ToolGroup>,
    kind: ToolKind,
) -> ResolvedTool {
    // 规则位：下单类工具只允许 direct，不参与组/预设/override 的商量。
    if kind == ToolKind::Order {
        return ResolvedTool {
            binding: ToolBinding::Direct,
            source: BindingSource::Policy,
            allowed: BindingSet::DIRECT_ONLY,
        };
    }

    let allowed = group.map_or(BindingSet::ALL, |group| group.allowed_bindings);
    let (binding, source) = ladder(tool, settings, group);
    if allowed.contains(binding) {
        return ResolvedTool {
            binding,
            source,
            allowed,
        };
    }

    // 不在允许集合里：单值集合就是唯一答案；否则回到组默认；没有组就取集合里
    // 固定顺序的第一个。与 dsalpha 的 `sole or group.default_binding` 一致，
    // 多一层兜底只是为了让"组默认不在允许集合里"这种配置错误不至于无解。
    let clamped = allowed
        .sole()
        .or_else(|| {
            group
                .map(|group| group.default_binding)
                .filter(|binding| allowed.contains(*binding))
        })
        .or_else(|| allowed.first())
        .unwrap_or(ToolBinding::Ptc);
    ResolvedTool {
        binding: clamped,
        source: BindingSource::Policy,
        allowed,
    }
}

/// 优先级阶梯（不含钳制）：override > preset > 组默认 > ptc。
fn ladder(
    tool: &str,
    settings: &BindingSettings,
    group: Option<ToolGroup>,
) -> (ToolBinding, BindingSource) {
    if let Some(binding) = settings.override_for(tool) {
        return (binding, BindingSource::User);
    }
    if settings.preset == Some(BindingPreset::PtcOnly) {
        return (ToolBinding::Ptc, BindingSource::Preset);
    }
    // 组默认就是 ptc 时来源仍是 `default`：那一档没有改变任何东西，页面不该
    // 显示"组决定了"（dsalpha 的 ladder 同样只在默认值 ≠ ptc 时报 group）。
    if let Some(group) = group.filter(|group| group.default_binding != ToolBinding::Ptc) {
        return (group.default_binding, BindingSource::Group);
    }
    (ToolBinding::Ptc, BindingSource::Default)
}

/// 一个 server 的工具按绑定拆成两条路。
///
/// `both` 在两边都出现（wrapper 与直接工具面都要）；`direct`-only 不在 `sandbox`，
/// `ptc`-only 不在 `direct`。T3 生成 overlay、T4 注入工具面直接消费这份结果，
/// 不再各自按 `binding` 字符串分叉。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingSplit {
    /// 生成沙箱 wrapper 的工具（`ptc` + `both`）。
    pub sandbox: Vec<String>,
    /// 注入直接工具面的工具（`direct` + `both`）。
    pub direct: Vec<String>,
}

/// 按绑定拆分工具名。保持输入顺序，重复名原样保留（去重是 T4 按折叠名做的事）。
#[must_use]
pub fn split_tools<T: AsRef<str>>(
    tools: impl IntoIterator<Item = (T, ToolBinding)>,
) -> BindingSplit {
    let mut split = BindingSplit::default();
    for (name, binding) in tools {
        let name = name.as_ref().to_owned();
        if binding.is_sandboxed() {
            split.sandbox.push(name.clone());
        }
        if binding.is_direct() {
            split.direct.push(name);
        }
    }
    split
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(preset: Option<BindingPreset>, overrides: &[(&str, ToolBinding)]) -> BindingSettings {
        BindingSettings {
            preset,
            overrides: overrides
                .iter()
                .map(|(name, binding)| ((*name).to_owned(), *binding))
                .collect(),
        }
    }

    fn all_group(default: ToolBinding) -> ToolGroup {
        ToolGroup::new(default, BindingSet::ALL)
    }

    /// 验收 1/6：override 压过 preset 与组默认。
    #[test]
    fn user_override_wins_over_preset_and_group() {
        let settings = settings(
            Some(BindingPreset::PtcOnly),
            &[("Get Stock Data", ToolBinding::Direct)],
        );
        let resolved = resolve_tool(
            "get-stock-data",
            &settings,
            Some(all_group(ToolBinding::Both)),
            ToolKind::Standard,
        );
        assert_eq!(resolved.binding, ToolBinding::Direct);
        assert_eq!(resolved.source, BindingSource::User);
    }

    /// 验收 2/6：override 查找按折叠名，原始拼写可以任意。
    #[test]
    fn override_lookup_is_folded() {
        let settings = settings(None, &[("get_stock_data", ToolBinding::Both)]);
        let resolved = resolve_tool(
            "Get Stock Data",
            &settings,
            None,
            ToolKind::Standard,
        );
        assert_eq!(resolved.binding, ToolBinding::Both);
        assert_eq!(resolved.source, BindingSource::User);
    }

    /// 验收 3/6：没有 override 时，行预设压过组默认。
    #[test]
    fn preset_ptc_only_wins_over_group_default() {
        let settings = settings(Some(BindingPreset::PtcOnly), &[]);
        let resolved = resolve_tool(
            "read_file",
            &settings,
            Some(all_group(ToolBinding::Direct)),
            ToolKind::Standard,
        );
        assert_eq!(resolved.binding, ToolBinding::Ptc);
        assert_eq!(resolved.source, BindingSource::Preset);
    }

    /// 验收 4/6：没有 override / 预设时，组默认生效。
    #[test]
    fn group_default_applies_without_override_or_preset() {
        let settings = settings(None, &[]);
        let resolved = resolve_tool(
            "read_file",
            &settings,
            Some(all_group(ToolBinding::Both)),
            ToolKind::Standard,
        );
        assert_eq!(resolved.binding, ToolBinding::Both);
        assert_eq!(resolved.source, BindingSource::Group);
    }

    /// 验收 5/6：组默认就是 ptc 时来源是 default（不是 group）。
    #[test]
    fn untouched_tool_falls_back_to_ptc() {
        let settings = settings(None, &[]);
        let resolved = resolve_tool("read_file", &settings, None, ToolKind::Standard);
        assert_eq!(resolved.binding, ToolBinding::Ptc);
        assert_eq!(resolved.source, BindingSource::Default);
    }

    /// 验收 6/6：钳制。组只允许 direct 时，override 想给 ptc 也会被钳成 direct 并标 policy。
    #[test]
    fn group_allowed_set_clamps_override_and_reports_policy() {
        let settings = settings(None, &[("write_file", ToolBinding::Ptc)]);
        let group = ToolGroup::new(
            ToolBinding::Direct,
            BindingSet::DIRECT_ONLY.union(BindingSet::BOTH_ONLY),
        );
        let resolved = resolve_tool("write_file", &settings, Some(group), ToolKind::Standard);
        assert_eq!(resolved.binding, ToolBinding::Direct);
        assert_eq!(resolved.source, BindingSource::Policy);
        assert_eq!(resolved.allowed, group.allowed_bindings);
    }

    /// 钳制的反方向：组只允许 ptc 时，override 想给 direct 也会被钳回 ptc。
    #[test]
    fn clamp_works_in_the_other_direction_too() {
        let settings = settings(None, &[("read_file", ToolBinding::Direct)]);
        let group = ToolGroup::new(ToolBinding::Ptc, BindingSet::PTC_ONLY);
        let resolved = resolve_tool("read_file", &settings, Some(group), ToolKind::Standard);
        assert_eq!(resolved.binding, ToolBinding::Ptc);
        assert_eq!(resolved.source, BindingSource::Policy);
    }

    /// 硬规则：下单类工具永远 direct，override/preset/组一律无效，来源固定 policy。
    #[test]
    fn order_tool_is_always_direct_and_reports_policy() {
        let settings = settings(
            Some(BindingPreset::PtcOnly),
            &[("place_order", ToolBinding::Ptc)],
        );
        let group = all_group(ToolBinding::Both);
        let resolved = resolve_tool("place_order", &settings, Some(group), ToolKind::Order);
        assert_eq!(resolved.binding, ToolBinding::Direct);
        assert_eq!(resolved.source, BindingSource::Policy);
        assert_eq!(resolved.allowed, BindingSet::DIRECT_ONLY);
    }

    /// v1 没有券商：分类函数对任何名字都返回 Standard（规则位先留）。
    #[test]
    fn v1_has_no_order_tools_yet() {
        for name in ["place_order", "submit_trade", "cancel"] {
            assert_eq!(classify_tool(name), ToolKind::Standard);
        }
    }

    /// 验收：`both` 两边都有，direct-only 不进沙箱，ptc-only 不进直接工具面。
    #[test]
    fn split_keeps_both_on_both_paths_and_exclusive_bindings_apart() {
        let split = split_tools([
            ("read_file", ToolBinding::Ptc),
            ("write_file", ToolBinding::Direct),
            ("search", ToolBinding::Both),
        ]);
        assert_eq!(split.sandbox, ["read_file", "search"]);
        assert_eq!(split.direct, ["write_file", "search"]);
        assert!(!split.direct.contains(&"read_file".to_owned()));
        assert!(!split.sandbox.contains(&"write_file".to_owned()));
        assert!(split.sandbox.contains(&"search".to_owned()));
        assert!(split.direct.contains(&"search".to_owned()));
    }

    #[test]
    fn binding_strings_round_trip() {
        for binding in ToolBinding::ALL {
            assert_eq!(ToolBinding::parse(binding.as_str()), Some(binding));
        }
        assert_eq!(ToolBinding::parse("sandbox"), None);
        assert_eq!(BindingPreset::parse("ptc_only"), Some(BindingPreset::PtcOnly));
        assert_eq!(BindingPreset::parse("direct_only"), None);
    }

    #[test]
    fn legacy_duplicate_overrides_resolve_deterministically() {
        let settings = settings(
            None,
            &[
                ("Get Stock Data", ToolBinding::Ptc),
                ("get-stock-data", ToolBinding::Direct),
            ],
        );
        // BTreeMap 按原始键排序，排在后面的（小写）赢。
        assert_eq!(
            resolve_tool("get_stock_data", &settings, None, ToolKind::Standard).binding,
            ToolBinding::Direct
        );
    }

    #[test]
    fn set_override_replaces_every_synonym_spelling() {
        let mut settings = settings(None, &[("Get Stock Data", ToolBinding::Direct)]);
        settings.set_override("get-stock-data", ToolBinding::Both);
        assert_eq!(settings.overrides.len(), 1);
        assert_eq!(
            settings.override_for("getstockdata"),
            Some(ToolBinding::Both)
        );
        assert!(settings.remove_override("GET_STOCK_DATA"));
        assert!(settings.overrides.is_empty());
    }
}

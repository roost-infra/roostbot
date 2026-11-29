//! 工作区级工具面配置（ADR 0032，issue #193）。
//!
//! 三件事在这个形状里：
//!
//! 1. **裁剪**：`enabled_tools` / `disabled_tools` 是内置工具名与 MCP 工具名
//!    （`<server>__<tool>`）的白/黑名单；`enabled_mcp_servers` 是 MCP server 级
//!    白名单。
//! 2. **暴露模式**：`detailed`（原样）/ `compact`（描述压成一行），直接决定系统
//!    前缀的大小。
//! 3. **默认值**：全空 + `detailed` = 今天的行为。工作区没有配置行时读出来就是
//!    它，所以"没配过"与"配成默认值"在**行为**上等价，在存储上仍可区分
//!    （不写默认行，见 ADR 0032 §2.1）。
//!
//! 校验（未知名 / 冲突）在写入时做，不在这个类型里做：判断"这个工具名是否存在"
//! 需要看部署的内置工具集合与工作区可见的 MCP server，那是 API 层的知识。

use serde::{Deserialize, Serialize};

/// 工具描述怎么进工具面。
///
/// 与预设（`assets/mcp/*.json`）的 `tool_exposure_mode` 是**同一套词表的两个层面**：
/// 预设的 `summary` / `detailed` 描述"这个 server 的工具描述要多完整"，工作区的
/// `compact` 是"整个工具面再压一道"。两者的 `detailed` 都是"原样"。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposureMode {
    /// 服务端描述原样进工具面（今天的默认行为）。
    #[default]
    Detailed,
    /// 每条描述压成一行、≤ [`COMPACT_DESCRIPTION_CHARS`] 字符；
    /// **参数 schema 原样保留**（模型要靠它传参，压 schema 等于让调用失败）。
    Compact,
}

/// `compact` 模式下工具描述的长度上限（字符，不是字节）。
///
/// 比预设的 `summary`（160）更狠：这里是"整个工具面"的一刀，目的是让前缀明显变小。
pub const COMPACT_DESCRIPTION_CHARS: usize = 80;

impl ToolExposureMode {
    /// 数据库 / 查询参数里的字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Detailed => "detailed",
            Self::Compact => "compact",
        }
    }

    /// 只接受 `detailed` / `compact`；其它一律 `None`（由 API 翻成 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "detailed" => Some(Self::Detailed),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    /// 这个模式下这条描述该长什么样。
    #[must_use]
    pub fn describe(self, description: &str) -> String {
        match self {
            Self::Detailed => description.to_owned(),
            Self::Compact => compact_description(description),
        }
    }
}

/// 压成一行：换行与连续空白折成单个空格，超长截断，**总长（含省略号）不超过
/// [`COMPACT_DESCRIPTION_CHARS`]**。
///
/// 不按句号切（中文正文里句号常见，但英文句点也出现在 `e.g.` / `1.2` 里）——
/// 只压空白 + 截断，规则可预测，测试可以逐字断言。
#[must_use]
pub fn compact_description(description: &str) -> String {
    let one_line = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= COMPACT_DESCRIPTION_CHARS {
        return one_line;
    }
    // 省略号也算一个字符：上限是"进工具面的天数"，不是"正文长度"。
    let mut out: String = one_line
        .chars()
        .take(COMPACT_DESCRIPTION_CHARS - 1)
        .collect();
    out.push('…');
    out
}

/// 工作区级工具面配置。
///
/// `deny` 永远赢，与 `bots.tools_deny` / `bot_resolver::allowed_by` 同一口径。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceToolSettings {
    /// 白名单：非空时只剩这些。空 = 不限制（与 `bots.tools_allow` 语义一致）。
    pub enabled_tools: Vec<String>,
    /// 黑名单：命中即下线，**永远赢**。
    pub disabled_tools: Vec<String>,
    /// MCP server 白名单：非空时只保留这些 server 的工具（按原始 server 名判定）。
    pub enabled_mcp_servers: Vec<String>,
    /// 描述压缩策略；缺省 `detailed`（= 不改变行为）。
    pub tool_exposure_mode: ToolExposureMode,
}

impl WorkspaceToolSettings {
    /// 这个工具名在工作区这一层允不允许出现。
    ///
    /// 判定顺序（与 ADR 0032 §2.2 一致）：
    /// 1. `disabled_tools` 命中 → 否（黑名单优先）；
    /// 2. 名字含 `__`（= MCP 工具）且 `enabled_mcp_servers` 非空 → 前缀必须在名单里；
    /// 3. `enabled_tools` 非空 → 必须命中（MCP 工具可以按全名或按 server 前缀命中，
    ///    这样"整台 server 打开"不用逐条列工具）。
    #[must_use]
    pub fn allows(&self, tool_name: &str) -> bool {
        self.allows_with_mcp_server(
            tool_name,
            tool_name.split_once("__").map(|(server, _)| server),
        )
    }

    /// 判定注册表里的工具：使用注册时的原始 server 名，不从截断的工具名推导身份。
    #[must_use]
    pub fn allows_with_mcp_server(&self, tool_name: &str, server: Option<&str>) -> bool {
        if self.disabled_tools.iter().any(|name| name == tool_name) {
            return false;
        }
        // 内置工具名不含 `__`；含 `__` 的一律按 MCP 工具处理（fail closed 的一侧：
        // 将来若有内置工具带 `__`，它会被 server 白名单一起挡掉，见 ADR 0032 §3）。
        if (server.is_some() || tool_name.contains("__"))
            && !self.enabled_mcp_servers.is_empty()
            && !server
                .is_some_and(|server| self.enabled_mcp_servers.iter().any(|name| name == server))
        {
            return false;
        }
        if self.enabled_tools.is_empty() {
            return true;
        }
        self.enabled_tools.iter().any(|allowed| {
            allowed == tool_name
                || server.is_some_and(|server| allowed == server && !allowed.contains("__"))
        })
    }

    /// 这份配置是否等于默认（不裁剪 + `detailed`）。
    ///
    /// 用来决定"要不要省掉一次装配"：默认配置不装饰、不裁剪，工具面逐字不变。
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.enabled_tools.is_empty()
            && self.disabled_tools.is_empty()
            && self.enabled_mcp_servers.is_empty()
            && self.tool_exposure_mode == ToolExposureMode::Detailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_allow_everything() {
        let settings = WorkspaceToolSettings::default();
        assert!(settings.is_default());
        assert!(settings.allows("execute_code"));
        assert!(settings.allows("gh__create_issue"));
    }

    #[test]
    fn deny_wins_over_allow() {
        let settings = WorkspaceToolSettings {
            enabled_tools: vec!["execute_code".to_owned()],
            disabled_tools: vec!["execute_code".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        assert!(!settings.allows("execute_code"));
    }

    #[test]
    fn allow_list_is_exact_for_builtin_tools() {
        let settings = WorkspaceToolSettings {
            enabled_tools: vec!["read_file".to_owned(), "grep".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        assert!(settings.allows("read_file"));
        assert!(settings.allows("grep"));
        assert!(!settings.allows("execute_code"));
        // 空 allow 的那条路不受影响：MCP 工具被白名单挡掉（它不在名单里）。
        assert!(!settings.allows("gh__create_issue"));
    }

    #[test]
    fn server_whitelist_only_touches_mcp_tools() {
        let settings = WorkspaceToolSettings {
            enabled_mcp_servers: vec!["gh".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        assert!(settings.allows("gh__create_issue"));
        assert!(!settings.allows("other__create_issue"));
        // 内置工具名没有 `__`，不受 server 白名单影响。
        assert!(settings.allows("execute_code"));
    }

    #[test]
    fn allow_list_accepts_a_whole_server_prefix() {
        let settings = WorkspaceToolSettings {
            enabled_tools: vec!["gh".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        assert!(settings.allows("gh__create_issue"));
        assert!(!settings.allows("execute_code"));
    }

    #[test]
    fn compact_collapses_whitespace_and_caps_length() {
        let long = "第一行说明\n\n第二行还有更多内容".to_owned() + &"填充".repeat(200);
        let compact = ToolExposureMode::Compact.describe(&long);
        assert!(!compact.contains('\n'), "compact 必须是一行: {compact}");
        assert_eq!(
            compact.chars().count(),
            COMPACT_DESCRIPTION_CHARS,
            "省略号计入上限：截断后正好是上限"
        );
        assert!(compact.ends_with('…'));
        // detailed 原样。
        assert_eq!(ToolExposureMode::Detailed.describe(&long), long);
    }

    #[test]
    fn compact_keeps_short_descriptions_intact() {
        assert_eq!(
            ToolExposureMode::Compact.describe("  读文件  "),
            "读文件",
            "空白归一但不加省略号"
        );
        assert_eq!(ToolExposureMode::Compact.describe(""), "");
    }

    #[test]
    fn exposure_mode_round_trips_through_strings() {
        for mode in [ToolExposureMode::Detailed, ToolExposureMode::Compact] {
            assert_eq!(ToolExposureMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(ToolExposureMode::parse("summary"), None);
        assert_eq!(ToolExposureMode::parse(""), None);
    }

    #[test]
    fn settings_deserialize_with_defaults() {
        let settings: WorkspaceToolSettings =
            serde_json::from_str(r#"{"disabled_tools":["execute_code"]}"#).expect("缺键用默认");
        assert_eq!(settings.disabled_tools, vec!["execute_code".to_owned()]);
        assert_eq!(settings.tool_exposure_mode, ToolExposureMode::Detailed);
        assert!(settings.enabled_tools.is_empty());
    }
}

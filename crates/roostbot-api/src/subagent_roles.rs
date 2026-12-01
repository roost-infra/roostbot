//! 子代理角色预设（issue #190 的第 4 条，对接 #177）。
//!
//! 一个角色 = **提示词 + 工具面 + 预载技能**，三者都在
//! [`assets/subagent-roles/catalog.json`](../../../assets/subagent-roles/catalog.json)
//! 里，用 `include_str!` 编进二进制（与 `bot_market` / `platform_skills` 同一个理由：
//! 同一个 build 的所有部署提供同一份目录，运行时不需要资产目录）。
//!
//! ## 为什么是配置而不是代码
//!
//! `docs/design/agent-gaps.md` 的结论是"角色 = 提示词 + 工具面（配置而非代码）"。
//! 把五个角色写成 `match` 分支会让"加一个角色"变成一次发版；写进 JSON 之后，
//! 加角色只是改这一份文件，校验（名字唯一、工具名非空、技能名非空）在第一次
//! 读取时炸，而不是等某个子代理跑到一半。
//!
//! ## 三条生效路径
//!
//! 1. **工具面**：`tools`（白名单，空 = 不收窄）与 `deny_tools`（黑名单，永远
//!    压过白名单）在 `spawn_run` 里与 bot / grant 的权限快照**相交**——角色只会
//!    让工具面更窄，永远不会凭空给出 bot 没有的工具；
//! 2. **预载技能**：`skills` 并进这一回合的技能白名单，清单里因此出现它们，
//!    子代理第一次需要时就能读正文（`load_skill` / `.agents/skills/<name>/SKILL.md`）；
//! 3. **角色提示词**：`role_prompt` 由 `sync_session_system` 追加成会话 system 的
//!    last 段（在基础提示 → 身份 → 画像 → 技能清单之后），前缀缓存语义不变
//!    ——它对这个线程是常量。
//!
//! 角色名存在子线程的 `settings.metadata.role`（迁移无需求：`settings` 是 jsonb）。

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// 编译进来的角色目录。路径相对 crate 的 `CARGO_MANIFEST_DIR`，不受工作目录影响。
pub const ROLES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/subagent-roles/catalog.json"
));

/// 省略 `agent_type` 时用的角色名。
pub const DEFAULT_ROLE: &str = "general-purpose";

/// 目录里的一个角色。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolePreset {
    /// 角色名（`spawn_agent` 的 `agent_type` 用的就是它）。
    pub name: String,
    /// 一句话说明（出现在 `GET /api/v1/subagents/roles` 与工具描述里）。
    pub description: String,
    /// 追加进会话 system 的角色提示词（方法论 / 输出格式 / 禁止编造）。
    #[serde(default)]
    pub role_prompt: String,
    /// 工具白名单；空 = 不收窄（继承 bot 的工具面）。
    #[serde(default)]
    pub tools: Vec<String>,
    /// 工具黑名单；永远压过白名单。
    #[serde(default)]
    pub deny_tools: Vec<String>,
    /// 预载技能名（并进这一回合的技能白名单）。
    #[serde(default)]
    pub skills: Vec<String>,
}

impl RolePreset {
    /// 工具面是否**什么都没收窄**（此时 `start_turn` 不必动权限快照）。
    #[must_use]
    pub fn narrows_nothing(&self) -> bool {
        self.tools.is_empty() && self.deny_tools.is_empty() && self.skills.is_empty()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    roles: Vec<RolePreset>,
}

/// 目录坏了是什么样：名字重复、名字为空、工具/技能名带空白。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RoleCatalogError {
    #[error("角色目录解析失败: {0}")]
    Parse(String),
    #[error("角色目录为空")]
    Empty,
    #[error("角色名重复: {0}")]
    Duplicate(String),
    #[error("角色名非法（空白或含空格）: {0}")]
    IllegalName(String),
    #[error("角色 {role} 里有非法的名字: {value}")]
    IllegalEntry { role: String, value: String },
}

/// 解析 + 校验一份目录（纯函数，单测直接喂坏 JSON）。
///
/// 校验规则刻意严格：目录是**编进二进制**的，坏数据应当在第一次读取时炸，
/// 而不是让某个子代理带着半个工具面跑起来。
pub fn parse(raw: &str) -> Result<Vec<RolePreset>, RoleCatalogError> {
    let catalog: Catalog =
        serde_json::from_str(raw).map_err(|err| RoleCatalogError::Parse(err.to_string()))?;
    if catalog.roles.is_empty() {
        return Err(RoleCatalogError::Empty);
    }
    let mut seen = std::collections::HashSet::new();
    for role in &catalog.roles {
        let name = role.name.trim();
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(RoleCatalogError::IllegalName(role.name.clone()));
        }
        if !seen.insert(name.to_lowercase()) {
            return Err(RoleCatalogError::Duplicate(role.name.clone()));
        }
        for value in role
            .tools
            .iter()
            .chain(role.deny_tools.iter())
            .chain(role.skills.iter())
        {
            if value.trim().is_empty() {
                return Err(RoleCatalogError::IllegalEntry {
                    role: role.name.clone(),
                    value: value.clone(),
                });
            }
        }
    }
    Ok(catalog.roles)
}

/// 全局目录（第一次访问时解析；坏了直接 panic——见 [`parse`] 的文档）。
#[must_use]
pub fn all() -> &'static [RolePreset] {
    static CATALOG: OnceLock<Vec<RolePreset>> = OnceLock::new();
    CATALOG
        .get_or_init(|| parse(ROLES_JSON).unwrap_or_else(|err| panic!("内置角色目录损坏: {err}")))
}

/// 按名字找角色（大小写不敏感；空白名 → `None`）。
#[must_use]
pub fn get(name: &str) -> Option<&'static RolePreset> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    all()
        .iter()
        .find(|role| role.name.eq_ignore_ascii_case(name))
}

/// 解析 `agent_type`：`None` / 空白 → 默认角色；未知名字 → `None`（调用方决定
/// 是"退回默认"还是"拒绝"）。
#[must_use]
pub fn resolve(agent_type: Option<&str>) -> Option<&'static RolePreset> {
    match agent_type.map(str::trim).filter(|name| !name.is_empty()) {
        None => get(DEFAULT_ROLE),
        Some(name) => get(name),
    }
}

/// 一条线程的角色预设（issue #190）。
///
/// 角色名存在子线程的 `settings.metadata.subagent.role`（spawn 时写入）。普通
/// 线程、未知角色、空角色名一律 `None` —— 调用方因此不需要各自判"是不是子代理"。
#[must_use]
pub fn for_thread(thread: Option<&roostbot_protocol::Thread>) -> Option<&'static RolePreset> {
    let thread = thread?;
    let meta = thread.settings.metadata.as_ref()?.subagent.as_ref()?;
    get(&meta.role)
}

/// 拼进 `spawn_agent` 工具描述的一行角色清单（模型据此选 `agent_type`）。
#[must_use]
pub fn describe_for_tool() -> String {
    all()
        .iter()
        .map(|role| format!("{}（{}）", role.name, role.description))
        .collect::<Vec<_>>()
        .join("；")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_catalog_is_valid_and_has_the_documented_roles() {
        let roles = all();
        assert!(roles.len() >= 4, "内置目录太少: {}", roles.len());
        for name in [
            "general-purpose",
            "research",
            "data-prep",
            "equity-analyst",
            "report-builder",
        ] {
            assert!(get(name).is_some(), "缺少角色 {name}");
        }
        // 名字唯一（`parse` 已校验，这里再断言一次线上的结果）。
        let mut names: Vec<&str> = roles.iter().map(|role| role.name.as_str()).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    #[test]
    fn research_role_narrows_the_tool_surface() {
        let role = get("research").expect("research 角色存在");
        assert!(role.tools.contains(&"read_file".to_owned()));
        assert!(role.deny_tools.contains(&"write_file".to_owned()));
        assert!(!role.role_prompt.trim().is_empty());
        assert!(!role.narrows_nothing());
    }

    #[test]
    fn lookup_is_case_insensitive_and_blank_is_none() {
        assert_eq!(
            get("RESEARCH").map(|role| role.name.as_str()),
            Some("research")
        );
        assert!(get("  ").is_none());
        assert!(get("nope").is_none());
    }

    #[test]
    fn resolve_defaults_to_general_purpose() {
        assert_eq!(
            resolve(None).map(|role| role.name.as_str()),
            Some(DEFAULT_ROLE)
        );
        assert_eq!(
            resolve(Some("  ")).map(|role| role.name.as_str()),
            Some(DEFAULT_ROLE)
        );
        assert!(resolve(Some("nope")).is_none());
    }

    #[test]
    fn duplicate_and_illegal_names_are_rejected() {
        let duplicate = r#"{"roles":[
            {"name":"a","description":"x"},
            {"name":"A","description":"y"}
        ]}"#;
        assert_eq!(
            parse(duplicate).unwrap_err(),
            RoleCatalogError::Duplicate("A".to_owned())
        );

        let illegal = r#"{"roles":[{"name":"a b","description":"x"}]}"#;
        assert_eq!(
            parse(illegal).unwrap_err(),
            RoleCatalogError::IllegalName("a b".to_owned())
        );

        let empty = r#"{"roles":[]}"#;
        assert_eq!(parse(empty).unwrap_err(), RoleCatalogError::Empty);

        let blank_tool = r#"{"roles":[{"name":"a","description":"x","tools":[" "]}]}"#;
        assert!(matches!(
            parse(blank_tool).unwrap_err(),
            RoleCatalogError::IllegalEntry { .. }
        ));
    }

    #[test]
    fn the_tool_description_lists_every_role() {
        let text = describe_for_tool();
        for role in all() {
            assert!(text.contains(&role.name), "工具描述缺少 {}", role.name);
        }
    }

    /// 角色只能收窄工具面，但收窄到的名字必须**真的存在**：一个拼错的名字在
    /// `narrow_tools` 里只是被静默忽略，模型却会以为这个角色有那个工具。
    ///
    /// `KNOWN_TOOL_NAMES` 是 bot-market 的 allow 准入集合（旧名映射 / 存量修复用），
    /// 不含按回合装配的 `load_skill`；后者用工具层常量单独证明。
    #[test]
    fn every_role_tool_is_a_known_tool_name() {
        let capability_tools = [roostbot_tools::LOAD_SKILL_TOOL];
        for role in all() {
            for name in role.tools.iter().chain(role.deny_tools.iter()) {
                // 尾部 `*` 是动态命名空间（MCP 的 `<server>__<tool>` 在定义角色
                // 时还不存在）。它只在 `TurnTools` 的 allow/deny 里按前缀匹配，
                // 不需要逐个出现在已知工具名清单里（issue #309）。
                let dynamic = name.ends_with('*') && name.len() > 1;
                assert!(
                    crate::bot_tool_names::KNOWN_TOOL_NAMES.contains(&name.as_str())
                        || capability_tools.contains(&name.as_str())
                        || dynamic,
                    "角色 {} 引用了不存在的工具 {name}",
                    role.name
                );
            }
        }
    }

    /// 预载技能必须解析得到（`load_skill` 的实际解析层）。这条断言就是
    /// #177 的「分析技能可被 load_skill 命中」：角色把技能名并进白名单，若
    /// `assets/skills/` 里没有对应资产，模型看到的是一个永远读不到的名字。
    #[test]
    fn every_preloaded_skill_resolves_to_a_platform_skill() {
        for role in all() {
            for name in &role.skills {
                assert!(
                    crate::platform_skills::get(name).is_some(),
                    "角色 {} 预载了不存在的技能 {name}",
                    role.name
                );
            }
        }
    }

    /// #177 的四条角色工具矩阵：研究只读、数据准备有行情、分析师有行情 + 联网 +
    /// 持仓/历史、报告成稿能读输入与格式技能。断言的是"角色具备完成本职工作的
    /// 最小工具面"。
    ///
    /// 另钉一条安全边界：**子代理不授予 `publish_artifact`**。子代理的输入可能
    /// 包含被检索内容（新闻 / 网页），由它直接发布共享制品等于让外部内容影响
    /// "把哪个文件变成可分享链接"；发布留给持有用户上下文的父代理。
    ///
    /// 必须落在 `deny_tools` 而不是"白名单里没有"：`tools` 为空的角色（包括默认的
    /// `general-purpose`）会继承父代理的全部工具，只有 deny 能挡住。`deny_tools`
    /// 永远压过白名单（`bot_resolver::TurnTools::with_role`）。
    #[test]
    fn investment_roles_cover_the_research_workflow() {
        let research = get("research").expect("research");
        assert!(research.tools.contains(&"web_search".to_owned()));
        assert!(research.tools.contains(&"news".to_owned()));
        assert!(research.tools.contains(&"workspace_history".to_owned()));
        assert!(research.deny_tools.contains(&"write_file".to_owned()));
        assert!(
            !research
                .tools
                .iter()
                .any(|tool| tool.as_str() == "web_fetch")
        );

        let data_prep = get("data-prep").expect("data-prep");
        assert!(data_prep.tools.contains(&"execute_code".to_owned()));
        for market in ["get_quote", "get_daily_prices", "get_market_overview"] {
            assert!(
                data_prep.tools.contains(&market.to_owned()),
                "data-prep 缺少行情工具 {market}"
            );
        }

        let analyst = get("equity-analyst").expect("equity-analyst");
        for tool in [
            "execute_code",
            "web_search",
            "news",
            "portfolio",
            "workspace_history",
            "get_quote",
            "get_daily_prices",
            "get_market_overview",
        ] {
            assert!(
                analyst.tools.contains(&tool.to_owned()),
                "equity-analyst 缺少工具 {tool}"
            );
        }
        assert!(
            analyst
                .skills
                .iter()
                .any(|skill| skill.as_str() == "equity-research")
        );

        let report = get("report-builder").expect("report-builder");
        assert!(report.tools.contains(&"read_file".to_owned()));
        assert!(
            report
                .skills
                .iter()
                .any(|skill| skill.as_str() == "html-report")
        );

        for role in all() {
            assert!(
                role.deny_tools
                    .iter()
                    .any(|tool| tool.as_str() == "publish_artifact"),
                "角色 {} 必须 deny publish_artifact：tools 为空的角色会继承父代理全部工具",
                role.name
            );
        }
        // 省略 `agent_type` 时落到默认角色；它只有 deny 这一道防线。
        let default = resolve(None).expect("默认角色");
        assert!(
            default
                .deny_tools
                .iter()
                .any(|tool| tool.as_str() == "publish_artifact"),
            "默认角色也必须在 deny 里挡住 publish_artifact"
        );
    }
}

//! 内置（platform）技能：随二进制发布的 SKILL.md 资产。
//!
//! 三件事只有这一处知道：
//!
//! 1. **有哪些**：[`PLATFORM_SKILLS`] 是唯一清单，名字 = `assets/skills/` 下的目录名；
//!    正文用 `include_str!` **编进二进制**，所以运行时不需要资产目录，容器里也不会
//!    因为少挂一个卷而"技能不见了"。
//! 2. **怎么展示**：`description` 从 SKILL.md 的 frontmatter 解析（与用户技能的读法
//!    同一套 [`crate::skills_sync::parse_frontmatter`]），不另写一份容易漂移的摘要。
//! 3. **怎么解析**：消息级技能先看工作区 `.agents/skills/<name>/SKILL.md`，再退回这里
//!    （见 [`crate::message_skills`]）。内置技能由 `skills_sync` **物化**到工作区，
//!    目录只读（文件工具拒绝 write/remove）；用户同名技能覆盖这一层。
//!    二进制里的正文仍是没有磁盘文件时的兜底。
//!
//! 只读语义的落点：`GET /skills` 里 `origin = "platform"`、`editable = false`、
//! `deletable = false`、`enabled` 恒为 true；用户新建同名技能时**遮住**内置项
//! （行上 `shadows_inherited = true`），内置行从列表里消失——与工作区遮住用户级
//! 是同一条规则，只是多了一层。

use serde_json::{Value, json};

use crate::skills_sync::parse_frontmatter;

/// 一份内置技能。正文是编译期嵌入的 `&'static str`。
#[derive(Debug, Clone, Copy)]
pub struct PlatformSkill {
    /// 技能名（同时是 `assets/skills/` 的目录名与 SKILL.md 的 frontmatter `name`）。
    pub name: &'static str,
    /// 入口文件（与用户技能同口径：`SKILL.md`）。
    pub entry: &'static str,
    /// SKILL.md 全文（含 frontmatter）。
    pub content: &'static str,
}

impl PlatformSkill {
    /// frontmatter 里的 `description`；解析不到就是空串（列表仍然可用）。
    #[must_use]
    pub fn description(&self) -> String {
        parse_frontmatter(self.content).1.unwrap_or_default()
    }

    /// 去掉 frontmatter 的正文——注入到上下文里的就是这一段。
    #[must_use]
    pub fn body(&self) -> &'static str {
        crate::skills_sync::strip_frontmatter(self.content)
    }

    /// 入口文件的字节数（列表里的 `size_bytes`）。
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.content.len() as u64
    }

    /// `GET /skills` 的行。形状对齐前端 `SkillInfo`（与 `routes::skills::skill_json` 同键）。
    ///
    /// `shadows_inherited` 恒为 false：内置层在下面，没有更低的一层可遮。
    #[must_use]
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "scope": "platform",
            "origin": "platform",
            // 内置技能不自带可调工具：工具面是这一轮的工具注册表，不是技能属性。
            "tool_count": 0,
            "tools": Vec::<String>::new(),
            "plugin_id": Value::Null,
            "disabled_scope": Value::Null,
            "shadows_inherited": false,
            "source": "platform",
            "description": self.description(),
            "size_bytes": self.size_bytes(),
            "file_count": 1,
            "entry": self.entry,
            "command": Value::Null,
            "allowed_tools": [],
            "confirmed": true,
            // 只读：不可停用、不可改名、不可删除（前端据此不画按钮）。
            "enabled": true,
            "editable": false,
            "deletable": false,
            "created_at": Value::Null,
            "updated_at": Value::Null,
        })
    }
}

/// 入口文件名（与 `roostbot_store::DEFAULT_ENTRY_PATH` 一致，这里写字面量是为了
/// 让 const 表保持 `'static`）。
const ENTRY: &str = "SKILL.md";

macro_rules! platform_skill {
    ($name:literal) => {
        PlatformSkill {
            name: $name,
            entry: ENTRY,
            content: include_str!(concat!("../../../assets/skills/", $name, "/SKILL.md")),
        }
    };
}

/// 内置技能清单。顺序 = 展示顺序（列表出口会按名字再排一次）。
pub const PLATFORM_SKILLS: &[PlatformSkill] = &[
    platform_skill!("3-statements"),
    platform_skill!("a-share-dragon-tiger"),
    platform_skill!("a-share-fundamentals"),
    platform_skill!("a-share-limit-up"),
    platform_skill!("a-share-market-review"),
    platform_skill!("browser"),
    platform_skill!("catalyst-calendar"),
    platform_skill!("chart-annotation"),
    platform_skill!("check-deck"),
    platform_skill!("check-model"),
    platform_skill!("company-profile"),
    platform_skill!("competitive-analysis"),
    platform_skill!("comps-analysis"),
    platform_skill!("dcf-model"),
    platform_skill!("docx"),
    platform_skill!("earnings-analysis"),
    platform_skill!("earnings-preview"),
    platform_skill!("html-report"),
    platform_skill!("idea-generation"),
    platform_skill!("impact-analysis"),
    platform_skill!("initiating-coverage"),
    platform_skill!("inline-widget"),
    platform_skill!("interactive-dashboard"),
    platform_skill!("langalpha-doc"),
    platform_skill!("market-regime"),
    platform_skill!("market-watch"),
    platform_skill!("model-update"),
    platform_skill!("morning-note"),
    platform_skill!("onboarding"),
    platform_skill!("pdf"),
    platform_skill!("portfolio-diagnosis"),
    platform_skill!("pptx"),
    platform_skill!("research-conventions"),
    platform_skill!("run-workflow"),
    platform_skill!("sec-filing-review"),
    platform_skill!("sec-ownership"),
    platform_skill!("sector-overview"),
    platform_skill!("sepa-trend-template"),
    platform_skill!("thesis-tracker"),
    platform_skill!("trade-pitch"),
    platform_skill!("ui-design"),
    platform_skill!("web-scraping"),
    platform_skill!("x-api"),
    platform_skill!("xlsx"),
];

/// 按名字取一份内置技能（大小写不敏感，与技能名的作用域规则一致）。
#[must_use]
pub fn get(name: &str) -> Option<&'static PlatformSkill> {
    let name = name.trim();
    PLATFORM_SKILLS
        .iter()
        .find(|skill| skill.name.eq_ignore_ascii_case(name))
}

/// 小写名字集合：列表合并时用来判断"这一行遮住了哪一层"。
#[must_use]
pub fn names_lower() -> std::collections::HashSet<String> {
    PLATFORM_SKILLS
        .iter()
        .map(|skill| skill.name.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 44 个资产都在，名字唯一，frontmatter 与常量表的 `name` 一致。
    #[test]
    fn all_assets_are_embedded_and_named_consistently() {
        assert_eq!(PLATFORM_SKILLS.len(), 44);
        let mut seen = std::collections::HashSet::new();
        for skill in PLATFORM_SKILLS {
            assert!(seen.insert(skill.name), "技能名重复: {}", skill.name);
            let (name, description) = parse_frontmatter(skill.content);
            assert_eq!(name.as_deref(), Some(skill.name), "frontmatter name 不一致");
            let description = description.unwrap_or_default();
            assert!(
                !description.is_empty(),
                "{} 缺少 frontmatter description",
                skill.name
            );
        }
        let expected = [
            "3-statements",
            "a-share-dragon-tiger",
            "a-share-fundamentals",
            "a-share-limit-up",
            "a-share-market-review",
            "browser",
            "catalyst-calendar",
            "chart-annotation",
            "check-deck",
            "check-model",
            "company-profile",
            "competitive-analysis",
            "comps-analysis",
            "dcf-model",
            "docx",
            "earnings-analysis",
            "earnings-preview",
            "html-report",
            "idea-generation",
            "impact-analysis",
            "initiating-coverage",
            "inline-widget",
            "interactive-dashboard",
            "langalpha-doc",
            "market-regime",
            "market-watch",
            "model-update",
            "morning-note",
            "onboarding",
            "pdf",
            "portfolio-diagnosis",
            "pptx",
            "research-conventions",
            "run-workflow",
            "sec-filing-review",
            "sec-ownership",
            "sector-overview",
            "sepa-trend-template",
            "thesis-tracker",
            "trade-pitch",
            "ui-design",
            "web-scraping",
            "x-api",
            "xlsx",
        ];
        let actual: Vec<&str> = PLATFORM_SKILLS.iter().map(|skill| skill.name).collect();
        assert_eq!(actual, expected);
    }

    /// 大小写不敏感查找，未知名字返回 None。
    #[test]
    fn lookup_is_case_insensitive() {
        assert!(get("chart-annotation").is_some());
        assert!(get("CHART-Annotation").is_some());
        assert!(get("  morning-note  ").is_some());
        assert!(get("no-such-skill").is_none());
        assert!(get("").is_none());
    }

    /// 列表行是只读的 platform 形状：不可停用 / 不可编辑 / 不占工具面。
    #[test]
    fn json_row_is_platform_and_read_only() {
        let row = get("market-watch").expect("内置技能").json();
        assert_eq!(row["name"], "market-watch");
        assert_eq!(row["origin"], "platform");
        assert_eq!(row["scope"], "platform");
        assert_eq!(row["enabled"], true);
        assert_eq!(row["editable"], false);
        assert_eq!(row["deletable"], false);
        assert_eq!(row["shadows_inherited"], false);
        assert_eq!(row["plugin_id"], Value::Null);
        assert_eq!(row["disabled_scope"], Value::Null);
        assert_eq!(row["tool_count"], 0);
        assert_eq!(row["tools"], json!([]));
        assert_eq!(row["command"], Value::Null);
        assert!(row["description"].as_str().is_some_and(|d| !d.is_empty()));
    }

    /// 注入正文不含 frontmatter（上下文里不出现 `name:` / `description:` 头）。
    #[test]
    fn body_drops_the_frontmatter() {
        let skill = get("research-conventions").expect("内置技能");
        let body = skill.body();
        assert!(body.starts_with("# Research Conventions"), "{body:.80}");
        assert!(!body.contains("description: The evidence"));
        assert!(skill.content.len() > body.len());
    }

    /// 把 Availability 段切掉：那一节**就是**用来说"没有这个工具"的，检查要跳过它。
    fn without_availability(body: &str) -> String {
        const HEADING: &str = "## Availability in this deployment";
        let Some(start) = body.find(HEADING) else {
            return body.to_owned();
        };
        let after = &body[start + HEADING.len()..];
        let end = after
            .find("\n## ")
            .map_or(body.len(), |i| start + HEADING.len() + i);
        format!("{}{}", &body[..start], &body[end..])
    }

    /// Availability 之外不能出现本部署不存在的工具名：正文只能讲真能调用的东西。
    ///
    /// 缺口写进 Availability 是**要求**（取不到就直说），所以检查必须先切掉那一节；
    /// 切掉之后还出现名字，就是在正文里假装能调用。
    #[test]
    fn assets_do_not_claim_missing_tools_outside_availability() {
        const MISSING: &[&str] = &[
            "WebSearch",
            "WebFetch",
            "get_company_overview",
            "yf_analysis",
            "get_sec_filing",
            "get_earnings_calendar",
            "get_options_chain",
            "watch_market",
            "run_workflow",
            "spawn_subagent",
        ];
        for skill in PLATFORM_SKILLS {
            let body = without_availability(skill.body());
            for needle in MISSING {
                assert!(
                    !body.contains(needle),
                    "{} 在 Availability 之外仍引用不存在的工具 {needle}",
                    skill.name
                );
            }
        }
    }

    /// 迁进来的技能都要说清"本部署没有什么"：没有 Availability 段的资产必须
    /// 一个不存在的工具都不提（老的 8 个就是这种形态）。
    #[test]
    fn every_skill_names_its_gaps_or_claims_nothing() {
        for skill in PLATFORM_SKILLS {
            let claims_gaps = skill.content.contains("## Availability in this deployment");
            let body = without_availability(skill.body());
            let mentions_pack_files = body.contains("(not shipped here)");
            assert!(
                claims_gaps || !mentions_pack_files,
                "{} 引用了未随二进制发布的附件，却没有 Availability 段",
                skill.name
            );
        }
    }
}

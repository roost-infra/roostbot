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

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use roostbot_agent::tool::ToolRegistry;
use serde_json::{Value, json};

use crate::skills_sync::parse_frontmatter;

/// 一份内置技能。正文是编译期嵌入的 `&'static str`。
///
/// 一个技能是**一个文件集**，不是一个文件：`pptx` 带三个验证脚本，
/// `interactive-dashboard` 带十个参考文件。入口（[`Self::entry`]）之外的文件
/// 走 [`Self::files`]，物化时整棵树写进 `.agents/skills/<name>/`。
#[derive(Debug, Clone, Copy)]
pub struct PlatformSkill {
    /// 技能名（同时是 `assets/skills/` 的目录名与 SKILL.md 的 frontmatter `name`）。
    pub name: &'static str,
    /// 入口文件（与用户技能同口径：`SKILL.md`）。
    pub entry: &'static str,
    /// SKILL.md 全文（含 frontmatter）。注入上下文与列表摘要都只读它。
    pub content: &'static str,
    /// 整包文件集：`(包内相对路径, 正文)`，**含**入口文件本身。
    ///
    /// 路径一律正斜杠、相对、无 `..`；`SKILL.md` 恒为第 0 项，其余按路径排序。
    /// 这样 [`crate::skills_sync`] 的整树哈希与 [`crate::skills_fs`] 的只读视图
    /// 都只需要遍历这一个数组。
    pub files: &'static [(&'static str, &'static str)],
    /// 需要先加载技能才对模型可见的工具（issue #93 / S3）。
    ///
    /// 这些工具**已经注册**在 registry 里（预注册），装配期按线程
    /// `skills_loaded` 过滤掉未加载的那些——不是逐个条件注册。这样同一份工具
    /// 定义（描述、schema、审批/并行语义）只有一处，门控只决定"这一步给不给模型看"。
    pub gated_tools: &'static [&'static str],
    /// 默认装载、但技能停用（DB `enabled=false` 或被 `bots.skills` 白名单排除）时
    /// 要移除的工具（issue #93 / S3）。
    ///
    /// 与 [`Self::gated_tools`] 的区别：这里的工具不要求"先读 SKILL.md"，
    /// 只要技能仍然可用就一直在工具面里；技能不可用时整族消失。
    pub switched_tools: &'static [&'static str],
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

    /// 入口文件的字节数。
    #[must_use]
    pub fn entry_bytes(&self) -> u64 {
        self.content.len() as u64
    }

    /// 整包字节数（所有随包文件之和，列表里的 `size_bytes`）。
    ///
    /// 单文件技能就等于入口长度，所以老的 39 个技能行为不变；多文件技能
    /// 在列表里显示的是真实磁盘占用，而不是 SKILL.md 一行。
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.files
            .iter()
            .map(|(_, body)| body.len() as u64)
            .sum::<u64>()
    }

    /// 随包文件数（列表里的 `file_count`）。
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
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
            // 工具面是这一轮装配出来的注册表（含 S3 门控），不是技能行的属性。
            "tool_count": 0,
            "tools": Vec::<String>::new(),
            "plugin_id": Value::Null,
            "disabled_scope": Value::Null,
            "shadows_inherited": false,
            "source": "platform",
            "description": self.description(),
            "size_bytes": self.size_bytes(),
            "file_count": self.file_count(),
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

/// 声明一份内置技能。
///
/// 单文件形态 `platform_skill!("pptx")` 只嵌 SKILL.md；多文件形态列出整包，
/// `(包内相对路径, 资产相对路径)` 成对——两者不同是因为包里可能叫 `start.sh`
/// 而资产里也正好叫 `start.sh`，写全两个路径是为了让 `include_str!` 的
/// 相对路径一眼可读。
macro_rules! platform_skill {
    ($name:literal) => {
        platform_skill!($name, [("SKILL.md", "SKILL.md")])
    };
    (
        $name:literal,
        gated_tools: [$($gated:literal),* $(,)?],
        switched_tools: [$($switched:literal),* $(,)?]
    ) => {
        platform_skill!(
            $name,
            [("SKILL.md", "SKILL.md")],
            gated_tools: [$($gated),*],
            switched_tools: [$($switched),*]
        )
    };
    ($name:literal, [$(($rel:literal, $src:literal)),* $(,)?]) => {
        platform_skill!($name, [$(($rel, $src)),*], gated_tools: [], switched_tools: [])
    };
    (
        $name:literal,
        [$(($rel:literal, $src:literal)),* $(,)?],
        gated_tools: [$($gated:literal),* $(,)?],
        switched_tools: [$($switched:literal),* $(,)?]
    ) => {
        PlatformSkill {
            name: $name,
            entry: ENTRY,
            content: include_str!(concat!("../../../assets/skills/", $name, "/SKILL.md")),
            files: &[$(
                (
                    $rel,
                    include_str!(concat!("../../../assets/skills/", $name, "/", $src)),
                ),
            )*],
            gated_tools: &[$($gated),*],
            switched_tools: &[$($switched),*],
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
    // issue #93 / S3：图表标注工具是**整族**门控的——
    // - `gated_tools`：没读过 SKILL.md（线程 `skills_loaded` 里没有）时对模型不可见；
    // - `switched_tools`：技能被 DB 停用或被 `bots.skills` 白名单排除时整族移除，
    //   即使线程里还留着旧的"已加载"记录。
    platform_skill!(
        "chart-annotation",
        gated_tools: [
            "draw_chart_annotation",
            "manage_chart_annotations"
        ],
        switched_tools: [
            "draw_chart_annotation",
            "manage_chart_annotations"
        ]
    ),
    platform_skill!("check-deck"),
    platform_skill!("check-model"),
    platform_skill!("company-note"),
    platform_skill!("company-profile"),
    platform_skill!("competitive-analysis"),
    platform_skill!("comps-analysis"),
    platform_skill!("daily-review"),
    platform_skill!("dcf-model"),
    platform_skill!(
        "docx",
        [
            ("SKILL.md", "SKILL.md"),
            ("scripts/comments.py", "scripts/comments.py"),
            ("scripts/docx_parts.py", "scripts/docx_parts.py"),
            ("scripts/redline.py", "scripts/redline.py"),
            ("scripts/render.py", "scripts/render.py"),
            ("scripts/validate.py", "scripts/validate.py"),
        ]
    ),
    platform_skill!("earnings-analysis"),
    platform_skill!("earnings-preview"),
    platform_skill!("equity-research"),
    platform_skill!("html-report"),
    platform_skill!("idea-generation"),
    platform_skill!("impact-analysis"),
    platform_skill!("initiating-coverage"),
    platform_skill!("inline-widget"),
    platform_skill!(
        "interactive-dashboard",
        [
            ("SKILL.md", "SKILL.md"),
            (
                "references/chart-patterns.md",
                "references/chart-patterns.md"
            ),
            ("references/requirements.txt", "references/requirements.txt"),
            (
                "references/server-main.fastapi-html.py",
                "references/server-main.fastapi-html.py"
            ),
            ("references/server-main.py", "references/server-main.py"),
            ("references/start.sh", "references/start.sh"),
            ("references/ui-components.md", "references/ui-components.md"),
            ("references/verification.md", "references/verification.md"),
            ("references/vite.config.js", "references/vite.config.js"),
        ]
    ),
    platform_skill!("langalpha-doc"),
    platform_skill!("market-regime"),
    platform_skill!("market-watch"),
    platform_skill!("model-update"),
    platform_skill!("morning-note"),
    platform_skill!("onboarding"),
    platform_skill!(
        "pdf",
        [
            ("SKILL.md", "SKILL.md"),
            ("scripts/extract.py", "scripts/extract.py"),
            ("scripts/forms.py", "scripts/forms.py"),
            ("scripts/info.py", "scripts/info.py"),
            ("scripts/pages.py", "scripts/pages.py"),
            ("scripts/render.py", "scripts/render.py"),
        ]
    ),
    platform_skill!("portfolio-diagnosis"),
    platform_skill!(
        "pptx",
        [
            ("SKILL.md", "SKILL.md"),
            ("scripts/check.py", "scripts/check.py"),
            ("scripts/extract.py", "scripts/extract.py"),
            ("scripts/render.py", "scripts/render.py"),
        ]
    ),
    platform_skill!("research-conventions"),
    platform_skill!("run-workflow"),
    platform_skill!("sec-filing-review"),
    platform_skill!("sec-ownership"),
    platform_skill!("sector-map"),
    platform_skill!("sector-overview"),
    platform_skill!("sepa-trend-template"),
    platform_skill!("thesis-tracker"),
    platform_skill!("trade-pitch"),
    platform_skill!("ui-design"),
    platform_skill!("web-scraping"),
    platform_skill!("x-api"),
    platform_skill!(
        "xlsx",
        [
            ("SKILL.md", "SKILL.md"),
            ("scripts/audit.py", "scripts/audit.py"),
            ("scripts/insert.py", "scripts/insert.py"),
            ("scripts/profile.py", "scripts/profile.py"),
            ("scripts/recalc.py", "scripts/recalc.py"),
            ("scripts/render.py", "scripts/render.py"),
        ]
    ),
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

/// 名字是否在集合里（大小写不敏感：线程设置里的历史数据不保证小写）。
fn listed(names: &[String], name: &str) -> bool {
    names
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

/// 本回合要从工具面移除的平台工具名（issue #93 / S3）。
///
/// 输入：
/// - `loaded`：线程已加载的技能（`ThreadSettings.skills_loaded` + 本轮消息级技能）；
/// - `available`：本回合**可用**的技能名，由 `sync_session_system` 的清单算出——
///   已经应用过"停用不进清单"与 `bots.skills` 白名单。`None` = 清单没算出来
///   （工作区/线程读不到，或这条起跑路径本来就没有技能清单）：**不门控**，
///   保持升级前的工具面，避免"技能服务不可用"被误判成"全部停用"。
///
/// 规则（两条独立，可同时命中）：
/// 1. `gated_tools`：技能可用但**未加载** → 不可见；
/// 2. `switched_tools`：技能**不可用**（DB 停用 / 白名单排除 / 被同名技能遮住）
///    → 移除，即使线程里还留着旧的已加载记录。
///
/// 返回值按名字排序去重，调用方只负责从 registry 摘掉——过滤发生在装配期的
/// 工具面层，不在每个工具的 `call` 里判断。
#[must_use]
pub fn hidden_tools(loaded: &[String], available: Option<&[String]>) -> Vec<&'static str> {
    let Some(available) = available else {
        return Vec::new();
    };
    let mut hidden: Vec<&'static str> = Vec::new();
    for skill in PLATFORM_SKILLS {
        if !listed(available, skill.name) {
            hidden.extend(skill.gated_tools.iter().copied());
            hidden.extend(skill.switched_tools.iter().copied());
        } else if !listed(loaded, skill.name) {
            hidden.extend(skill.gated_tools.iter().copied());
        }
    }
    hidden.sort_unstable();
    hidden.dedup();
    hidden
}

/// 按 [`hidden_tools`] 裁剪本回合 registry（issue #93 / S3）。
///
/// 放在身份窄化之后、MCP direct 工具并入之前：direct 工具里即使有同名项也不是
/// 平台技能声明的工具，不能被这条规则误删。`execute_code` 的二次装配在这之后，
/// 但它不在这份清单里。
#[must_use]
pub fn apply_tool_gating(
    registry: ToolRegistry,
    loaded: &[String],
    available: Option<&[String]>,
) -> ToolRegistry {
    let hidden = hidden_tools(loaded, available);
    for name in &hidden {
        registry.unregister(name);
    }
    if !hidden.is_empty() {
        tracing::debug!(
            removed = hidden.len(),
            tools = ?hidden,
            "按已加载技能裁剪本回合工具面"
        );
    }
    registry
}

/// 每步模型调用前的技能工具闸门。
///
/// 装配期不再把 `gated_tools` 从 registry 里摘掉：工具保持注册，闸门在
/// `before_model` 过滤广告面、在 `before_tool` 拒绝未加载的硬调用。这样读完
/// `SKILL.md` 的下一步就能看到工具，而不是等到下一回合。
#[derive(Debug)]
pub struct SkillToolGate {
    /// `None` = 本回合没有可信的技能清单，不门控（与 `hidden_tools` 同语义）。
    available: Option<HashSet<String>>,
    loaded: Mutex<HashSet<String>>,
    /// gated tool → 拥有它的技能名。
    owners: BTreeMap<&'static str, Vec<&'static str>>,
}

impl SkillToolGate {
    #[must_use]
    pub fn new(loaded: impl IntoIterator<Item = String>, available: &[String]) -> Self {
        let available: HashSet<String> = available.iter().map(|name| name.to_lowercase()).collect();
        let loaded = loaded.into_iter().map(|name| name.to_lowercase()).collect();
        let mut owners: BTreeMap<&'static str, Vec<&'static str>> = BTreeMap::new();
        for skill in PLATFORM_SKILLS {
            for tool in skill.gated_tools {
                owners.entry(tool).or_default().push(skill.name);
            }
        }
        Self {
            available: Some(available),
            loaded: Mutex::new(loaded),
            owners,
        }
    }

    /// `None` = 清单算不出来；装配方不建闸门，保持既有工具面。
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            available: None,
            loaded: Mutex::new(HashSet::new()),
            owners: BTreeMap::new(),
        }
    }

    pub fn mark_loaded(&self, name: &str) {
        self.loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_lowercase());
    }

    /// 这个工具这一模型步是否允许出现在工具面里。
    #[must_use]
    pub fn visible(&self, tool: &str) -> bool {
        let Some(available) = &self.available else {
            return true;
        };
        let Some(owners) = self.owners.get(tool) else {
            return true;
        };
        let loaded = self
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners
            .iter()
            .any(|skill| available.contains(*skill) && loaded.contains(*skill))
    }

    /// 隐藏时给模型的可读原因；`None` = 可见。
    #[must_use]
    pub fn hidden_reason(&self, tool: &str) -> Option<String> {
        if self.visible(tool) {
            return None;
        }
        let owners = self.owners.get(tool)?;
        let names = owners
            .iter()
            .filter(|name| {
                self.available
                    .as_ref()
                    .is_some_and(|available| available.contains(**name))
            })
            .copied()
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Some(format!("工具 `{tool}` 所属技能在本回合不可用"));
        }
        Some(format!(
            "工具 `{tool}` 属于技能 {}；先读 `.agents/skills/<name>/SKILL.md` 再使用",
            names.join(" / ")
        ))
    }
}

impl roostbot_agent::SkillToolGate for SkillToolGate {
    fn visible(&self, tool: &str) -> bool {
        Self::visible(self, tool)
    }

    fn hidden_reason(&self, tool: &str) -> Option<String> {
        Self::hidden_reason(self, tool)
    }

    fn mark_loaded(&self, name: &str) {
        Self::mark_loaded(self, name);
    }
}

/// 只按“技能不可用”移除工具；可用但未加载的 `gated_tools` 保留给
/// [`SkillToolGate`] 按步过滤（issue #93 / 同回合加载）。
#[must_use]
pub fn apply_available_tool_gating(
    registry: ToolRegistry,
    available: Option<&[String]>,
) -> ToolRegistry {
    let Some(available) = available else {
        return registry;
    };
    let mut removed: Vec<&'static str> = Vec::new();
    for skill in PLATFORM_SKILLS {
        if !listed(available, skill.name) {
            removed.extend(skill.gated_tools.iter().copied());
            removed.extend(skill.switched_tools.iter().copied());
        }
    }
    removed.sort_unstable();
    removed.dedup();
    for name in &removed {
        registry.unregister(name);
    }
    if !removed.is_empty() {
        tracing::debug!(
            removed = removed.len(),
            tools = ?removed,
            "按不可用技能移除工具"
        );
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 资产都在，名字唯一，frontmatter 与常量表的 `name` 一致。
    #[test]
    fn all_assets_are_embedded_and_named_consistently() {
        assert_eq!(PLATFORM_SKILLS.len(), 48);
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
            "company-note",
            "company-profile",
            "competitive-analysis",
            "comps-analysis",
            "daily-review",
            "dcf-model",
            "docx",
            "earnings-analysis",
            "earnings-preview",
            "equity-research",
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
            "sector-map",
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

    /// 一份技能的随包文件集必须自洽：入口第一、与 `content` 逐字节相同、路径是
    /// 包内正斜杠相对路径。
    ///
    /// `files[0].1 == content` 是硬约束而不是重复：`content` 是注入上下文的那一份，
    /// `files` 是物化到 `.agents/skills/` 的那一份。两份一旦漂移，模型读到的正文
    /// 与磁盘上的正文就不再是同一个文件，而清单哈希认的是后者。
    #[test]
    fn every_skill_ships_its_entry_first_and_byte_identical() {
        for skill in PLATFORM_SKILLS {
            assert!(
                !skill.files.is_empty(),
                "{} 的 files 不能为空：单文件技能也要有 SKILL.md 这一项",
                skill.name
            );
            let (rel, body) = skill.files[0];
            assert_eq!(rel, ENTRY, "{} 的第一项必须是入口 SKILL.md", skill.name);
            assert_eq!(
                body, skill.content,
                "{} 的 files[0] 必须与 content 逐字节相同",
                skill.name
            );
            assert_eq!(skill.entry_bytes(), skill.content.len() as u64);
            assert!(skill.file_count() >= 1);
            assert_eq!(
                skill.size_bytes(),
                skill.files.iter().map(|(_, b)| b.len() as u64).sum::<u64>(),
                "{} 的 size_bytes 必须是整包字节数",
                skill.name
            );
        }
    }

    /// 路径与体积都要过得了存储层的上限（`crates/roostbot-store/src/skill/mod.rs`）。
    ///
    /// 常量在这里复制而不是引用：内置技能比用户上传更该守住这些线（整包 1 MiB 是
    /// 上传口径），复制一份是为了让上限的任何松动都要在两侧各改一次。
    #[test]
    fn every_skill_fits_the_store_limits() {
        const MAX_SKILL_ENTRY_BYTES: usize = 64 * 1024;
        const MAX_SKILL_FILE_BYTES: usize = 1 << 20;
        const MAX_SKILL_BYTES: u64 = 1 << 20;
        const MAX_SKILL_FILES: usize = 64;

        for skill in PLATFORM_SKILLS {
            assert!(
                skill.files.len() <= MAX_SKILL_FILES,
                "{} 有 {} 个随包文件，超过 {MAX_SKILL_FILES}",
                skill.name,
                skill.files.len()
            );
            assert!(
                skill.content.len() <= MAX_SKILL_ENTRY_BYTES,
                "{} 的 SKILL.md 有 {} 字节，超过 {MAX_SKILL_ENTRY_BYTES}",
                skill.name,
                skill.content.len()
            );
            assert!(
                skill.size_bytes() <= MAX_SKILL_BYTES,
                "{} 整包 {} 字节，超过 {MAX_SKILL_BYTES}",
                skill.name,
                skill.size_bytes()
            );

            let mut seen = std::collections::HashSet::new();
            for (rel, body) in skill.files {
                assert!(seen.insert(*rel), "{} 的路径重复: {rel}", skill.name);
                assert!(
                    body.len() <= MAX_SKILL_FILE_BYTES,
                    "{} 的 {rel} 有 {} 字节，超过 {MAX_SKILL_FILE_BYTES}",
                    skill.name,
                    body.len()
                );
                assert!(!rel.starts_with('/'), "{} 的 {rel} 是绝对路径", skill.name);
                assert!(!rel.contains('\\'), "{} 的 {rel} 用了反斜杠", skill.name);
                assert!(!rel.is_empty(), "{} 有空路径", skill.name);
                for segment in rel.split('/') {
                    assert!(
                        !segment.is_empty() && segment != "." && segment != "..",
                        "{} 的 {rel} 不是规整的包内相对路径",
                        skill.name
                    );
                }
                // 编译产物不进二进制：`__pycache__` 与 `.pyc` 随解释器变化，
                // 会让同一份源码在不同机器上算出不同的树哈希。
                assert!(
                    !rel.contains("__pycache__") && !rel.ends_with(".pyc"),
                    "{} 的 {rel} 是编译产物，不该随包发布",
                    skill.name
                );
            }

            // 入口之外的文件按路径排序：清单哈希与 `files` 的遍历顺序都要求它稳定。
            let rest: Vec<&str> = skill.files.iter().skip(1).map(|(rel, _)| *rel).collect();
            let mut sorted = rest.clone();
            sorted.sort_unstable();
            assert_eq!(rest, sorted, "{} 的随包文件没有按路径排序", skill.name);
        }
    }

    /// 正文提到的每一个 `.agents/skills/<name>/…` 路径都必须是真的随包文件（或目录）。
    ///
    /// 技能正文教人"把脚本从 `.agents/skills/x/scripts/y.py` 抄出来再跑"，路径写错
    /// 一字符就是一次读不到的失败。这个测试把正文和 `files` 钉在一起：写了没发布，
    /// 或发布了没写，都要显式改一处。
    #[test]
    fn every_pack_path_named_in_prose_is_actually_shipped() {
        const PREFIX: &str = ".agents/skills/";

        for skill in PLATFORM_SKILLS {
            let body = skill.body();
            let mut rest = body;
            while let Some(at) = rest.find(PREFIX) {
                let after = &rest[at + PREFIX.len()..];
                let end = after
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(c, '`' | '"' | '\'' | ')' | ']' | ',' | ';' | '|')
                    })
                    .unwrap_or(after.len());
                let token = &after[..end];
                rest = &after[end..];
                if token.is_empty() || !token.contains('/') {
                    // 只提到挂载点本身（"materialized at `.agents/skills/`"），不是路径。
                    continue;
                }
                let (owner, rel) = token.split_once('/').expect("上面已确认含 /");
                let owner_skill = get(owner)
                    .unwrap_or_else(|| panic!("{} 提到了未知技能目录 {owner}", skill.name));
                let is_dir = rel.is_empty() || rel.ends_with('/');
                if is_dir {
                    assert!(
                        owner_skill
                            .files
                            .iter()
                            .any(|(path, _)| path.starts_with(rel)),
                        "{} 提到的目录 {PREFIX}{token} 里没有任何随包文件",
                        skill.name
                    );
                } else {
                    assert!(
                        owner_skill.files.iter().any(|(path, _)| *path == rel),
                        "{} 提到了 {}，但它不在 {} 的随包文件里",
                        skill.name,
                        token,
                        owner
                    );
                }
            }
        }
    }

    /// 多文件技能在列表行里的体积是整包真值，不是入口长度。
    ///
    /// 这是前端唯一的体积来源：`size_bytes` 若还等于 `entry_bytes()`，一个 236 KB 的
    /// xlsx 包会显示成 38 KB。
    #[test]
    fn json_reports_the_whole_pack_not_just_the_entry() {
        for name in ["xlsx", "pptx", "docx", "pdf", "interactive-dashboard"] {
            let skill = get(name).expect("多文件内置技能");
            let row = skill.json();
            assert!(skill.file_count() > 1, "{name} 应当是随包文件 > 1 的技能");
            assert_eq!(row["file_count"], skill.file_count(), "{name}");
            assert_eq!(row["size_bytes"], skill.size_bytes(), "{name}");
            assert!(
                skill.size_bytes() > skill.entry_bytes(),
                "{name} 的整包字节数必须大于入口，否则 files 没被算进去"
            );
            assert_eq!(row["entry"], "SKILL.md");
        }
        // 单文件技能行为不变。
        let single = get("ui-design").expect("单文件内置技能");
        assert_eq!(single.file_count(), 1);
        assert_eq!(single.size_bytes(), single.entry_bytes());
        assert_eq!(single.json()["file_count"], 1);
        assert_eq!(single.json()["size_bytes"], single.entry_bytes());
    }

    /// issue #93：首批只有 chart-annotation 声明工具；其余 guidance-only 技能留空。
    #[test]
    fn only_chart_annotation_declares_skill_tools() {
        let chart = get("chart-annotation").expect("内置技能");
        let expected = ["draw_chart_annotation", "manage_chart_annotations"];
        assert_eq!(chart.gated_tools, expected.as_slice());
        assert_eq!(chart.switched_tools, expected.as_slice());
        for skill in PLATFORM_SKILLS {
            if skill.name == "chart-annotation" {
                continue;
            }
            assert!(
                skill.gated_tools.is_empty(),
                "{} 不该有 gated_tools",
                skill.name
            );
            assert!(
                skill.switched_tools.is_empty(),
                "{} 不该有 switched_tools",
                skill.name
            );
        }
    }

    /// 同回合闸门：可用但未加载隐藏；读到 SKILL.md 后立即放行；不可用永远隐藏。
    #[test]
    fn per_step_gate_hides_until_loaded_and_respects_availability() {
        let available = vec!["chart-annotation".to_owned()];
        let gate = SkillToolGate::new(Vec::<String>::new(), &available);
        for tool in ["draw_chart_annotation", "manage_chart_annotations"] {
            assert!(!gate.visible(tool), "{tool} 未加载时应隐藏");
            assert!(gate.hidden_reason(tool).is_some());
        }
        assert!(gate.visible("read_file"), "非技能工具不应被门控");

        gate.mark_loaded("CHART-Annotation");
        assert!(gate.visible("draw_chart_annotation"));
        assert!(gate.visible("manage_chart_annotations"));

        let unavailable =
            SkillToolGate::new(["chart-annotation".to_owned()], &["other-skill".to_owned()]);
        assert!(!unavailable.visible("draw_chart_annotation"));
        assert!(unavailable.hidden_reason("draw_chart_annotation").is_some());

        let disabled = SkillToolGate::disabled();
        assert!(disabled.visible("draw_chart_annotation"));
    }

    /// 装配期只移除不可用技能的工具；可用但未加载的留给 per-step gate。
    #[test]
    fn assembly_gating_only_removes_unavailable_tools() {
        let registry = ToolRegistry::new();
        let available = vec!["chart-annotation".to_owned()];
        let registry = apply_available_tool_gating(registry, Some(&available));
        assert!(registry.get("draw_chart_annotation").is_none());
        // 用真实工具注册表时这里已被上游注册；空注册表只验证函数不 panic。
        let registry = apply_available_tool_gating(registry, None);
        assert!(registry.get("read_file").is_none());
    }

    /// issue #93 的过滤矩阵：未加载不可见、加载后出现、停用后整族消失、
    /// 没算出技能清单时完全不动工具面。
    #[test]
    fn gated_tools_follow_loaded_and_available_state() {
        let available = vec!["chart-annotation".to_owned()];
        let loaded = vec!["chart-annotation".to_owned()];
        let both = ["draw_chart_annotation", "manage_chart_annotations"];

        assert_eq!(
            hidden_tools(&[], Some(&available)),
            both.to_vec(),
            "未加载 chart-annotation：两个工具都不可见"
        );
        assert!(
            hidden_tools(&loaded, Some(&available)).is_empty(),
            "加载后工具面出现"
        );
        assert_eq!(
            hidden_tools(&loaded, Some(&[])),
            both.to_vec(),
            "DB 停用 / 白名单排除（可用集合里没有它）：即使已加载也要移除"
        );
        assert_eq!(
            hidden_tools(&[], Some(&[])),
            both.to_vec(),
            "停用且未加载：同样不可见"
        );
        // 大小写不敏感（历史设置 / 手工写入不一定小写）。
        assert!(hidden_tools(&["CHART-Annotation".to_owned()], Some(&available)).is_empty());
        // 可用集合里有别的技能不影响 chart：它仍然按自己的加载状态判断。
        assert_eq!(
            hidden_tools(
                &[],
                Some(&["chart-annotation".to_owned(), "market-watch".to_owned()])
            ),
            both.to_vec()
        );
        // 技能清单没算出来（工作区 / 线程读不到）：不门控，保持既有工具面。
        assert!(hidden_tools(&[], None).is_empty());
        assert!(hidden_tools(&loaded, None).is_empty());
    }

    /// issue #107 P2 的三个知识库技能可被读到，且 frontmatter 正文分得开。
    #[test]
    fn knowledge_skills_are_readable() {
        for (name, heading) in [
            ("daily-review", "# Daily Review"),
            ("company-note", "# Company Note"),
            ("sector-map", "# Sector Map"),
        ] {
            let skill = get(name).unwrap_or_else(|| panic!("缺少技能 {name}"));
            assert!(!skill.description().is_empty(), "{name} 缺 description");
            assert!(
                skill.body().starts_with(heading),
                "{name} 正文应以 {heading} 开头"
            );
            assert!(skill.body().contains("write_knowledge_note"), "{name}");
        }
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
            "yf_analysis",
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

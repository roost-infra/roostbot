//! 技能清单的渲染，以及"清单变了怎么进历史"（T7a 第 5 条 / T8b）。
//!
//! 为什么是**清单**而不是正文：技能是"读完才加载"的东西（`docs/design/skills-alignment.md`），
//! 每回合把所有 SKILL.md 塞进上下文会烧掉整个窗口；清单只含"有哪些、怎么用"。
//! 平台内置与用户技能在物化之后都是 `.agents/skills/<name>/SKILL.md`，激活方式
//! 都是去读这个文件。`load_skill` 仍可按名字取正文，但清单不再告诉模型内置技能
//! 没有工作区文件。来源（[`SkillPromptSource`]）只决定清单分节：平台在
//! Available Skills，用户/工作区/agent 自装在 Your skills。
//!
//! 三条硬要求：
//! 1. **纯函数渲染**：清单只含 `name + description`（外加固定的用法说明），排序固定，
//!    **不带时间戳、不带文件大小、不带 hash**——任何每次都会变的字节都会破坏前缀缓存。
//! 2. **会话级 + 追加**（T8b）：第一条清单写进线程（`ItemKind::SystemMessage`）作为
//!    会话级头部；之后只有内容变化才**追加**一条 in-history system/message。
//!    头部（system + tools + 历史）因此逐字节不变，缓存前缀不会整段失效。
//! 3. **用 hash 比较**：上次注入内容的 hash 存线程设置（`ThreadSettings.skills_hash`），
//!    没变就不写库、不追加——"每回合重建清单"不等于"每回合改写头部"。
//!    这个 hash 记的是**整条会话 system**（基础提示 + Bot 身份 + 投资画像 +
//!    技能清单，见 `system_prompt`）；`skills_append` 只是按字节判断"变了没有"，
//!    所以 persona 等身份字段变化也复用同一套追加语义。
//!
//! issue #92 的读触发加载只改**清单里的标注**：线程设置（`skills_loaded`）记录
//! 过被读过的技能，条目名字后标「已加载」；正文不重复注入——它已经在读过那次
//! `read_file` 的 tool result 里。标注本身改变渲染字节，因此沿用上面的
//! hash/追加语义（下一回合恰好追加一条，头部不改写）。
//!
//! 这里不再提供中间件：`insert(0, system)` 会随内容变化改写请求第 0 条，
//! 正是 T8b 要拆掉的偏差。

use std::fmt::Write as _;

use roostbot_store::SkillRecord;
use sha2::{Digest, Sha256};

/// 技能清单"从有到无"时追加的清除消息。
///
/// 会话级头部一旦写下就不再改写，所以清空也必须走**追加**：一条明确说
/// "现在没有可用技能"的 system/message 把旧清单覆盖掉（与 DSH 的空提示
/// 语义一致：后来者生效，但历史仍然可回放）。
pub const SKILLS_CLEARED: &str = "可用技能（Skills）：当前没有可用技能。\n";

/// 技能正文从哪一层来。
///
/// 物化之后两层都是工作区里的 `SKILL.md`。这个标记只决定清单分节：
/// 平台内置进 Available Skills，用户/工作区/agent 自装进 Your skills。
/// 同名时工作区项胜出（与 `GET /skills` 的 shadow 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillPromptSource {
    /// 用户/工作区 DB 技能或 agent 自装。
    #[default]
    Workspace,
    /// 平台内置（已物化到 `.agents/skills/<name>/SKILL.md`）。
    Platform,
}

/// 清单里的一项：只有列表需要的信息，没有正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPromptEntry {
    pub name: String,
    pub description: String,
    /// 正文来源（决定清单分节，不改变"去读 SKILL.md"这一条激活方式）。
    pub source: SkillPromptSource,
    /// 非空时在条目末尾标注 `(tools: a, b)`。S1 只透传已有的 `allowed_tools`；
    /// 平台技能的工具门控（S3 / #93）在回合装配期由
    /// [`crate::platform_skills::apply_tool_gating`] 处理，不改变清单形状。
    pub tools: Vec<String>,
    /// 线程设置里记录过这个技能已被读过（issue #92）。
    ///
    /// 只影响清单里的「已加载」标注——正文**不重复注入**：它已经在读过它的
    /// 那次 `read_file` 的 tool result 里（与 `load_skill` 的行为一致）。
    pub loaded: bool,
}

impl SkillPromptEntry {
    /// 从一条 DB 技能生成（描述缺席时用名字占位，保持每项都有两个字段）。
    #[must_use]
    pub fn from_record(record: &SkillRecord) -> Self {
        Self {
            name: record.name.clone(),
            description: record.description.clone().unwrap_or_default(),
            source: SkillPromptSource::Workspace,
            tools: record.allowed_tools.clone(),
            loaded: false,
        }
    }

    /// 工作区里的技能（用户/工作区 DB、agent 自装）。
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            source: SkillPromptSource::Workspace,
            tools: Vec::new(),
            loaded: false,
        }
    }

    /// 平台内置技能。物化之后正文在 `.agents/skills/<name>/SKILL.md`。
    #[must_use]
    pub fn platform(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            source: SkillPromptSource::Platform,
            tools: Vec::new(),
            loaded: false,
        }
    }

    /// 带工具标注的条目（用户技能的 `allowed_tools`）。
    #[must_use]
    pub fn with_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// 标记这个技能已在**线程级**设置里记录为已加载（issue #92）。
    #[must_use]
    pub fn with_loaded(mut self, loaded: bool) -> Self {
        self.loaded = loaded;
        self
    }
}

/// 渲染清单。`None` = 没有可用技能（不注入空的系统消息）。
///
/// 输出是纯函数：同样的输入**永远**是同样的字节，测试因此能断言"内容稳定"。
#[must_use]
pub fn render_skills_prompt(entries: &[SkillPromptEntry]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    // 同名只留一条，工作区项压过平台项（与 shadow 一致，不看输入顺序）。
    let mut chosen: Vec<&SkillPromptEntry> = Vec::new();
    for entry in entries {
        if let Some(existing) = chosen
            .iter_mut()
            .find(|item| item.name.eq_ignore_ascii_case(&entry.name))
        {
            if existing.source == SkillPromptSource::Platform
                && entry.source == SkillPromptSource::Workspace
            {
                *existing = entry;
            }
            continue;
        }
        chosen.push(entry);
    }
    chosen.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.name.cmp(&right.name))
    });

    let mut text = String::from(
        "## Available Skills\n\
         Skills provide specialized capabilities. To activate, read `.agents/skills/{name}/SKILL.md`.\n",
    );
    let mut yours = String::new();
    for entry in &chosen {
        if entry.source == SkillPromptSource::Workspace {
            push_skill_bullet(&mut yours, entry);
        } else {
            push_skill_bullet(&mut text, entry);
        }
    }
    if !yours.is_empty() {
        text.push_str("### Your skills\n");
        text.push_str(&yours);
    }
    Some(text)
}

/// 一条技能：`- **name**[: desc]`（已加载时在名字后标「（已加载）」），
/// 有工具白名单时再接 ` (tools: a, b)`。
///
/// 描述里的换行压成空格，保证一项一行——清单进系统提示，多行会把后面的条目拆碎。
fn push_skill_bullet(text: &mut String, entry: &SkillPromptEntry) {
    text.push_str("- **");
    text.push_str(&entry.name);
    text.push_str("**");
    if entry.loaded {
        // issue #92：线程设置记录过"读过这个 SKILL.md"。只是一个状态标注——
        // 正文不在这里重复注入（正文在读过它那次 `read_file` 的结果里）。
        text.push_str("（已加载）");
    }
    let description = entry.description.replace(['\r', '\n'], " ");
    if !description.is_empty() {
        text.push_str(": ");
        text.push_str(&description);
    }
    if !entry.tools.is_empty() {
        text.push_str(" (tools: ");
        text.push_str(&entry.tools.join(", "));
        text.push(')');
    }
    text.push('\n');
}

/// 清单内容的稳定 hash（`sha256:<hex>`）：只用于"变了没有"的比较。
///
/// 存进线程设置而不是只比对历史里的文本，是因为历史可能被压缩 shadow，
/// 而设置是独立的簿记；比较本身仍然是字节级的。
#[must_use]
pub fn content_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(7 + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        // 十六进制固定宽度，直接写进 out，避免一次临时分配。
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 本轮要不要往历史里追加一条 system/message；返回要追加的正文。
///
/// - `previous_hash`：线程设置里记录的上次注入内容的 hash（首选依据）；
/// - `last_injected`：历史里最后一条 system/message 的正文——hash 丢失
///   （老线程 / 设置被清）时的兜底，避免重复追加同一份清单；
/// - `rendered`：本轮渲染结果（`None` = 没有可用技能）。
///
/// 语义：
/// - 从未注入过且现在也没有 → `None`（不写空消息）；
/// - 内容没变 → `None`（没变不追加，这是头部不变量）；
/// - 内容变了 → 新清单；
/// - 从"有"变"无" → [`SKILLS_CLEARED`]（清空也走追加）。
#[must_use]
pub fn skills_append(
    previous_hash: Option<&str>,
    last_injected: Option<&str>,
    rendered: Option<&str>,
) -> Option<String> {
    let cleared_hash = content_hash(SKILLS_CLEARED);
    if let Some(text) = rendered {
        let digest = content_hash(text);
        let unchanged = previous_hash == Some(digest.as_str()) || last_injected == Some(text);
        (!unchanged).then(|| text.to_owned())
    } else {
        let injected = previous_hash.is_some() || last_injected.is_some();
        let already_cleared =
            previous_hash == Some(cleared_hash.as_str()) || last_injected == Some(SKILLS_CLEARED);
        (injected && !already_cleared).then(|| SKILLS_CLEARED.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_is_stable_and_excludes_bodies() {
        let entries = vec![
            SkillPromptEntry::new("review", "代码审查"),
            SkillPromptEntry::new("deploy", "发布流程\n第二行正文"),
        ];
        let first = render_skills_prompt(&entries).expect("有技能就有清单");
        // 顺序换了、重复了，输出仍然是同一份字节。
        let mut shuffled = entries.clone();
        shuffled.reverse();
        shuffled.push(entries[0].clone());
        assert_eq!(
            render_skills_prompt(&shuffled).as_deref(),
            Some(first.as_str())
        );
        assert!(!first.contains('\u{0}'));
        // 名称与描述都在，正文行（"第二行正文"）也在描述里——但它不是 SKILL.md 全文。
        assert!(first.contains("- **review**: 代码审查"), "{first}");
        assert!(first.contains("- **deploy**: 发布流程"), "{first}");
        assert!(first.contains("### Your skills"), "{first}");
        // 固定用法说明不随内容变化：激活方式是读 SKILL.md。
        assert!(
            first.contains("`.agents/skills/{name}/SKILL.md`"),
            "{first}"
        );
        assert!(first.starts_with("## Available Skills\n"), "{first}");
        assert!(render_skills_prompt(&[]).is_none());
    }

    #[test]
    fn platform_entries_tell_the_model_to_read_skill_md() {
        let entries = vec![
            SkillPromptEntry::new("review", "代码审查"),
            SkillPromptEntry::platform("market-watch", "盯盘"),
        ];
        let text = render_skills_prompt(&entries).expect("有技能就有清单");
        assert!(
            text.contains("- **market-watch**: 盯盘"),
            "平台技能在 Available Skills: {text}"
        );
        assert!(
            text.contains("### Your skills\n- **review**: 代码审查"),
            "{text}"
        );
        let available = text.split("### Your skills").next().expect("有分节");
        assert!(
            available.contains("- **market-watch**: 盯盘"),
            "{available}"
        );
        assert!(
            !available.contains("review"),
            "用户技能不混进平台节: {available}"
        );
        assert!(
            !text.contains("没有工作区文件"),
            "物化之后不能再让模型去空目录里找: {text}"
        );
        assert!(
            !text.contains("load_skill"),
            "激活方式是读 SKILL.md，清单不再把 load_skill 当成内置技能的唯一入口: {text}"
        );
    }

    #[test]
    fn tools_are_annotated_when_the_entry_declares_them() {
        let entries =
            vec![SkillPromptEntry::new("review", "代码审查").with_tools(["Read", "Bash"])];
        let text = render_skills_prompt(&entries).expect("有技能就有清单");
        assert!(
            text.contains("- **review**: 代码审查 (tools: Read, Bash)"),
            "{text}"
        );
    }

    /// 渲染层的兜底：同名两项同时进来时只保留工作区那条（内置项不多出一行）。
    ///
    /// 正常路径在 `turn_skill_prompt` 里就去掉了被遮住的内置项；这里钉住的是
    /// 不看输入顺序——否则模型会同时看到平台正文和用户正文两条指令。
    #[test]
    fn workspace_entry_wins_when_same_name_reaches_the_renderer() {
        let entries = vec![
            SkillPromptEntry::platform("market-watch", "内置版"),
            SkillPromptEntry::new("market-watch", "用户版"),
        ];
        let text = render_skills_prompt(&entries).expect("有技能就有清单");
        assert_eq!(text.matches("**market-watch**").count(), 1, "{text}");
        assert!(
            text.contains("### Your skills\n- **market-watch**: 用户版"),
            "{text}"
        );
        assert!(!text.contains("内置版"), "{text}");
    }

    #[test]
    fn rendering_has_no_timestamps_or_sizes() {
        let text = render_skills_prompt(&[SkillPromptEntry::new("a", "b")]).unwrap();
        let digits = text.matches(|ch: char| ch.is_ascii_digit()).count();
        assert_eq!(digits, 0, "清单里不该出现数字（时间戳 / 大小）: {text}");
    }

    /// issue #92：线程设置里记录过的技能标「已加载」，且**只标在名字后面**，
    /// 正文不进来；未加载的条目逐字节不变（S1 的清单形状不变）。
    #[test]
    fn loaded_skill_is_marked_without_injecting_the_body() {
        let unloaded = vec![
            SkillPromptEntry::new("review", "代码审查"),
            SkillPromptEntry::new("deploy", "发布流程"),
        ];
        let before = render_skills_prompt(&unloaded).expect("有技能就有清单");
        assert!(!before.contains("已加载"), "没有记录时不标注: {before}");

        let mut loaded = unloaded.clone();
        loaded[0].loaded = true;
        let after = render_skills_prompt(&loaded).expect("有技能就有清单");
        assert!(
            after.contains("- **review**（已加载）: 代码审查"),
            "条目要标注已加载: {after}"
        );
        assert!(
            after.contains("- **deploy**: 发布流程"),
            "未加载的条目保持原样: {after}"
        );
        assert_eq!(
            after.matches("已加载").count(),
            1,
            "只有被记录的那一项有标注: {after}"
        );
        // 标注改变渲染字节 → 走既有的 content_hash/skills_append 追加路径。
        assert_ne!(content_hash(&before), content_hash(&after));
        // 排序仍然稳定：标注不影响顺序。
        assert!(
            after.find("deploy").unwrap() < after.find("review").unwrap(),
            "顺序仍按名字排: {after}"
        );
    }

    #[test]
    fn content_hash_is_stable_and_distinguishes_bytes() {
        let a = content_hash("清单 A");
        assert_eq!(a, content_hash("清单 A"), "同输入同 hash（跨进程稳定）");
        assert!(a.starts_with("sha256:"));
        assert_eq!(a.len(), "sha256:".len() + 64);
        assert_ne!(a, content_hash("清单 B"));
        assert_ne!(a, content_hash("清单 A "), "多一个空格也是不同内容");
    }

    #[test]
    fn first_rendering_is_appended_as_the_session_head() {
        let rendered = render_skills_prompt(&[SkillPromptEntry::new("review", "代码审查")]);
        assert_eq!(
            skills_append(None, None, rendered.as_deref()).as_deref(),
            rendered.as_deref(),
            "第一次必须写入（它会成为会话级头部）"
        );
    }

    #[test]
    fn unchanged_list_is_never_appended_again() {
        let rendered =
            render_skills_prompt(&[SkillPromptEntry::new("review", "代码审查")]).unwrap();
        let digest = content_hash(&rendered);
        assert_eq!(
            skills_append(Some(&digest), Some(&rendered), Some(&rendered)),
            None,
            "内容没变就不追加（hash 命中）"
        );
        // hash 丢了（老线程 / 设置被清）时，文本兜底同样不追加。
        assert_eq!(skills_append(None, Some(&rendered), Some(&rendered)), None);
    }

    #[test]
    fn changed_list_appends_exactly_one_new_message() {
        let previous =
            render_skills_prompt(&[SkillPromptEntry::new("review", "代码审查")]).unwrap();
        let next = render_skills_prompt(&[
            SkillPromptEntry::new("review", "代码审查"),
            SkillPromptEntry::new("deploy", "发布"),
        ])
        .unwrap();
        let appended = skills_append(Some(&content_hash(&previous)), Some(&previous), Some(&next));
        assert_eq!(appended.as_deref(), Some(next.as_str()));
        // 同一内容再算一次 → 不追加（"恰好一条"，不是每回合一条）。
        assert_eq!(
            skills_append(Some(&content_hash(&next)), Some(&next), Some(&next)),
            None
        );
    }

    #[test]
    fn list_disappearing_appends_a_cleared_marker_once() {
        let previous =
            render_skills_prompt(&[SkillPromptEntry::new("review", "代码审查")]).unwrap();
        let first = skills_append(Some(&content_hash(&previous)), Some(&previous), None);
        assert_eq!(first.as_deref(), Some(SKILLS_CLEARED));
        // 清空消息本身是"最后一次注入"，再算一次不能追加第二遍。
        assert_eq!(
            skills_append(
                Some(&content_hash(SKILLS_CLEARED)),
                Some(SKILLS_CLEARED),
                None
            ),
            None
        );
        // 从未注入过、现在也没有 → 什么都不写。
        assert_eq!(skills_append(None, None, None), None);
    }
}

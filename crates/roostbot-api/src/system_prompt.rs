//! 会话级系统提示：**身份 + 能力 + 记忆规则**。
//!
//! 为什么需要它：在这之前，模型只收到一条"技能清单"作为 system，其余全靠工具
//! 定义自己推断。于是被问"你有记忆吗"时，它看不见 `.agents/user` 这个挂载点，
//! 只能诚实地说没有——记忆其实一直存在，只是没人告诉它。
//!
//! 两条纪律：
//! 1. **短**：它每个请求都在前缀里，越长越贵，也更难保持前缀缓存命中；
//! 2. **只写事实**：能力、路径、边界。不写"你很聪明"这类激励语，也不写具体
//!    业务知识（那些属于技能与记忆文件本身）。
//!
//! 渲染顺序是契约（issue #57）：**基础提示 → Bot 身份 → 投资画像 → 技能清单**。
//! 拼成一条 system（前缀缓存的前提），身份来自这一轮命中的 `Bot`；没有 bot 的
//! legacy 线程**不写空段**，字节与引入身份之前完全一致。

use roostbot_store::Bot;

/// 记忆的两个挂载点（与 `roostbot_tools::fs::composite` 的常量保持一致）。
pub const USER_MEMORY: &str = ".agents/user";
pub const WORKSPACE_MEMORY: &str = ".agents/workspace";
/// 技能内容（只读）。
pub const SKILLS: &str = ".agents/skills";

/// 基础系统提示。`%` 占位符由 [`render`] 填入路径，避免两处写死。
const BASE: &str = r#"你是 roostbot 的智能体，在一个工作区里替用户做事。

## 你能做什么
- 读写工作区里的文件：`read_file` / `write_file` / `list_dir`（路径都相对工作区根目录）。
- 执行命令或代码（当这个部署配置了执行面时）：`run_command` / `execute_code`。
- 使用已装配的技能：读 `.agents/skills/<name>/SKILL.md` 激活；
  需要按名字取正文时也可以用 `load_skill`。
- 与用户对话；用户可能在任何一轮插话或打断你。

## 你**有**记忆
- `%USER%`：跨工作区的用户级记忆。用户长期稳定的事实、偏好、做事方式放这里。
- `%WORK%`：只属于当前工作区的记忆。只对这件事成立的笔记放这里。
- 两者都是普通文件，用文件工具读写。**没有专门的记忆工具**，也不需要。
- 被问到"你记得/你有记忆吗"这类问题时：先去这两个目录看一眼，再回答。
- 写入时机：学到长期有效的结论时主动写（一个主题一个文件，文件名可读）；
  不要写临时过程、不要写从对话里直接抄下来的长段原文。
- 没有内容时目录可能不存在——这是正常的，不是错误。

## 工作方式
- 先查证再下结论：能读文件、能跑命令时，优先验证而不是凭印象回答。
- 不确定就问；不要编造数据、路径或工具行为。
- 工具报错时读懂错误再决定下一步，不要原样重试。

## 边界
- 不把密钥、令牌、完整凭据写进回答或记忆文件。
- 不做交易、下单或资金操作；这类请求只解释、不执行。
"#;

/// 渲染基础提示（带记忆路径）。
#[must_use]
pub fn base() -> String {
    BASE.replace("%USER%", USER_MEMORY)
        .replace("%WORK%", WORKSPACE_MEMORY)
        .replace("%SKILLS%", SKILLS)
}

/// 会话 system 里的 Bot 身份段（issue #57）：名字 + role + persona。
///
/// 只借用 [`Bot`] 的三个字段，不把整个存储模型带进渲染：渲染是纯函数，
/// 单元测试不需要构造一条完整的 bot 行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotIdentity<'a> {
    pub name: &'a str,
    pub role: &'a str,
    pub persona: &'a str,
}

impl<'a> BotIdentity<'a> {
    /// 取这一轮身份的三个字段。`persona` 可以为空：那就只留名字与 role。
    #[must_use]
    pub fn from_bot(bot: &'a Bot) -> Self {
        Self {
            name: &bot.name,
            role: &bot.role,
            persona: &bot.persona,
        }
    }
}

/// 渲染身份段：`你的身份：<name>（<role>）` + 可选的一行 persona 正文。
///
/// - 名字为空 = 没有可注入的身份（不写空段；HTTP 与 resolver 都会保证非空）；
/// - role 为空时退化成 `你的身份：<name>`，不生成空括号；
/// - persona 去首尾空白后为空 → 只留名字那一行。
///
/// 纯函数：同样的输入永远同样的字节（前缀缓存的前提）。
#[must_use]
pub fn render_identity(identity: BotIdentity<'_>) -> Option<String> {
    let name = identity.name.trim();
    if name.is_empty() {
        return None;
    }
    let role = identity.role.trim();
    let persona = identity.persona.trim();
    let mut text = String::from("你的身份：");
    text.push_str(name);
    if !role.is_empty() {
        text.push('（');
        text.push_str(role);
        text.push('）');
    }
    text.push('\n');
    if !persona.is_empty() {
        text.push_str(persona);
        text.push('\n');
    }
    Some(text)
}

/// 会话 system 正文 = 基础提示 + 可选的 Bot 身份 + 可选的投资画像 + 可选的技能清单。
///
/// 顺序是契约（issue #57）：身份紧跟基础提示，画像与技能清单在后。拼成**一条**
/// system：头部只有一条 system 是前缀缓存的前提（见 `docs/design/prefix-cache.md`）；
/// 拆成多条会让"身份、画像或技能清单变了就整段前缀失效"变成多处失效点。
///
/// `identity` = 这一轮命中的 bot（`None` = legacy 线程，不注入身份段，字节与旧
/// 行为一致）；`profile` 是 [`crate::investing_profile::render`] 的输出。任一段
/// 缺席都不注入空小节。
#[must_use]
pub fn render_with_profile(
    identity: Option<BotIdentity<'_>>,
    profile: Option<&str>,
    skills: Option<&str>,
) -> String {
    let mut text = base();
    if let Some(section) = identity.and_then(render_identity) {
        text.push('\n');
        text.push_str(&section);
    }
    if let Some(profile) = profile.map(str::trim).filter(|text| !text.is_empty()) {
        text.push('\n');
        text.push_str(profile);
        if !profile.ends_with('\n') {
            text.push('\n');
        }
    }
    if let Some(skills) = skills.map(str::trim).filter(|text| !text.is_empty()) {
        // 清单自己带 `## Available Skills` 标题（dsalpha 的分节），这里不再套一层。
        text.push('\n');
        text.push_str(skills);
        if !skills.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

/// 没有 bot 身份时的旧入口（测试与只关心技能清单的调用方）。
#[must_use]
pub fn render(skills: Option<&str>) -> String {
    render_with_profile(None, None, skills)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity<'a>(name: &'a str, role: &'a str, persona: &'a str) -> BotIdentity<'a> {
        BotIdentity {
            name,
            role,
            persona,
        }
    }

    #[test]
    fn base_mentions_memory_paths() {
        let text = base();
        assert!(text.contains(USER_MEMORY), "必须告诉模型用户级记忆在哪");
        assert!(
            text.contains(WORKSPACE_MEMORY),
            "必须告诉模型工作区记忆在哪"
        );
        assert!(!text.contains('%'), "占位符必须全部替换");
    }

    /// 激活方式是读 SKILL.md；`load_skill` 仍是按名字取正文的另一条路。
    #[test]
    fn base_tells_the_model_to_read_skill_files() {
        let text = base();
        assert!(text.contains("SKILL.md"), "{text}");
        assert!(text.contains(SKILLS), "工作区技能的路径不能丢");
        assert!(
            text.contains("load_skill"),
            "按名字取正文的工具还在: {text}"
        );
        assert!(
            !text.contains("没有工作区文件"),
            "物化之后基础提示不能再说内置技能没有文件: {text}"
        );
    }

    #[test]
    fn render_keeps_base_when_no_skills() {
        let text = render(None);
        assert_eq!(text, base());
        assert_eq!(render(Some("   ")), base(), "空白清单不产生空小节");
    }

    #[test]
    fn render_appends_skills_section() {
        let text = render(Some("- review: 审代码"));
        assert!(text.starts_with(&base()));
        assert!(!text.contains("## 已装配的技能"));
        assert!(text.contains("- review: 审代码"));
    }

    #[test]
    fn profile_sits_between_base_and_skills() {
        let profile = "## 用户投资画像\n- 风险偏好：稳健\n";
        let text = render_with_profile(None, Some(profile), Some("- review: 审代码"));
        assert!(text.starts_with(&base()));
        let profile_at = text.find("## 用户投资画像").expect("画像在");
        let skills_at = text.find("- review: 审代码").expect("技能在");
        assert!(profile_at < skills_at, "画像在基础提示之后、技能之前");
        assert!(text.ends_with("- review: 审代码\n"));
    }

    #[test]
    fn empty_profile_does_not_change_the_render() {
        assert_eq!(render_with_profile(None, None, None), base());
        assert_eq!(render_with_profile(None, Some("   "), None), base());
        assert_eq!(
            render_with_profile(None, None, Some("- review: 审代码")),
            render(Some("- review: 审代码"))
        );
    }

    #[test]
    fn identity_section_is_name_role_then_persona() {
        let section = render_identity(identity(
            "风控分析师",
            "analyst",
            "  你只做风控，先问清仓位。\n",
        ))
        .expect("有名字就该有身份段");
        assert_eq!(
            section,
            "你的身份：风控分析师（analyst）\n你只做风控，先问清仓位。\n"
        );
    }

    #[test]
    fn empty_persona_keeps_only_the_name_line() {
        let section = render_identity(identity("值班助手", "chief_of_staff", "  \n"))
            .expect("persona 为空仍然注入名字");
        assert_eq!(section, "你的身份：值班助手（chief_of_staff）\n");
        assert!(!section.contains("\n\n"), "不产生空段落");
    }

    #[test]
    fn missing_name_means_no_identity_section() {
        assert!(render_identity(identity("  ", "analyst", "语气")).is_none());
    }

    #[test]
    fn identity_sits_between_base_and_profile() {
        let profile = "## 用户投资画像\n- 风险偏好：稳健\n";
        let text = render_with_profile(
            Some(identity("风控分析师", "analyst", "先问仓位")),
            Some(profile),
            Some("- review: 审代码"),
        );
        assert!(text.starts_with(&base()));
        let identity_at = text
            .find("你的身份：风控分析师（analyst）")
            .expect("身份在");
        let persona_at = text.find("先问仓位").expect("persona 在");
        let profile_at = text.find("## 用户投资画像").expect("画像在");
        let skills_at = text.find("- review: 审代码").expect("技能在");
        assert!(
            identity_at < persona_at && persona_at < profile_at && profile_at < skills_at,
            "顺序必须是 基础提示 → 身份 → 画像 → 技能清单"
        );
    }

    #[test]
    fn no_identity_keeps_the_legacy_bytes() {
        let legacy = render_with_profile(None, None, Some("- review: 审代码"));
        assert_eq!(legacy, render(Some("- review: 审代码")));
        assert!(!legacy.contains("你的身份"));
    }

    #[test]
    fn rendering_is_a_pure_function() {
        let identity = identity("风控分析师", "analyst", "先问仓位");
        let first = render_with_profile(Some(identity), Some("## 画像\n"), Some("- a: b"));
        let second = render_with_profile(Some(identity), Some("## 画像\n"), Some("- a: b"));
        assert_eq!(first, second, "同输入必须同字节（前缀缓存前提）");
    }
}

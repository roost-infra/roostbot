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
- 使用已装配的技能：清单里标「内置」的没有工作区文件，用 `load_skill` 取正文；
  其余技能是 `.agents/skills` 下的说明文件，按需读。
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

/// 会话 system 正文 = 基础提示 + 可选的投资画像 + 可选的技能清单。
///
/// 拼成**一条** system：头部只有一条 system 是前缀缓存的前提（见
/// `docs/design/prefix-cache.md`）；拆成多条会让"画像或技能清单变了就整段
/// 前缀失效"变成多处失效点。
///
/// `profile` 是 [`crate::investing_profile::render`] 的输出：一段以 `##` 开头、
/// 以换行结尾的纯函数文本。`None` = 用户没有设置，不注入空小节。
#[must_use]
pub fn render_with_profile(profile: Option<&str>, skills: Option<&str>) -> String {
    let mut text = base();
    if let Some(profile) = profile.map(str::trim).filter(|text| !text.is_empty()) {
        text.push('\n');
        text.push_str(profile);
        if !profile.ends_with('\n') {
            text.push('\n');
        }
    }
    if let Some(skills) = skills.map(str::trim).filter(|text| !text.is_empty()) {
        text.push_str("\n## 已装配的技能\n\n");
        text.push_str(skills);
        text.push('\n');
    }
    text
}

/// 没有投资画像时的旧入口（测试与只关心技能清单的调用方）。
#[must_use]
pub fn render(skills: Option<&str>) -> String {
    render_with_profile(None, skills)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// 内置技能没有工作区文件：基础提示必须给出 `load_skill` 这一条取正文的路。
    #[test]
    fn base_tells_the_model_to_load_builtin_skills() {
        let text = base();
        assert!(text.contains("load_skill"), "{text}");
        assert!(text.contains("内置"), "{text}");
        assert!(text.contains(SKILLS), "工作区技能的路径不能丢");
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
        assert!(text.contains("## 已装配的技能"));
        assert!(text.contains("- review: 审代码"));
    }

    #[test]
    fn profile_sits_between_base_and_skills() {
        let profile = "## 用户投资画像\n- 风险偏好：稳健\n";
        let text = render_with_profile(Some(profile), Some("- review: 审代码"));
        assert!(text.starts_with(&base()));
        let profile_at = text.find("## 用户投资画像").expect("画像在");
        let skills_at = text.find("## 已装配的技能").expect("技能在");
        assert!(profile_at < skills_at, "画像在基础提示之后、技能之前");
        assert!(text.ends_with("- review: 审代码\n"));
    }

    #[test]
    fn empty_profile_does_not_change_the_render() {
        assert_eq!(render_with_profile(None, None), base());
        assert_eq!(render_with_profile(Some("   "), None), base());
        assert_eq!(
            render_with_profile(None, Some("- review: 审代码")),
            render(Some("- review: 审代码"))
        );
    }
}

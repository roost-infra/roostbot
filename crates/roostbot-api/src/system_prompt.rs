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
//! ## 组件化（issue #194）
//!
//! 提示词不再是一个大常量，而是**段注册表** [`SEGMENTS`]：每段有 `id`、适用
//! role、渲染函数，按注册顺序拼接。静态段的正文在 `prompts/*.md`，编译期用
//! `include_str!` 嵌入；模板只做 `{{name}}` 占位符替换（不引入模板引擎/新依赖）。
//!
//! 新增一个纯静态段 = **加一个 `.md` 文件 + 在 [`SEGMENTS`] 里加一条**，不需要
//! 改渲染引擎。需要动态数据（身份 / 画像 / 技能）的段才增加一个
//! [`SegmentRenderer`] 变体——那是新能力，不是"加一段"。
//!
//! 渲染顺序是契约（issue #57 / #175 / #188 / #190 / #194）：**基础提示 →
//! 记忆规则 → 引用规则 → 输出规则 → 股票分析工作流 → 运行时上下文 →
//! Bot 身份 → 子代理角色 → 投资画像 → 技能清单**。拼成一条 system
//! 是前缀缓存的前提；order 本身也进 [`registry_hash`]，顺序变了就是一次显式的
//! 版本变化。其中「运行时上下文」是 issue #188 的**动态段**（工作区、时区规则、
//! 记忆索引、任务目录，见 [`crate::runtime_context`]），静态的「记忆规则」仍在
//! `prompts/runtime_context.md` 里。
//!
//! 角色只影响**哪些段参与拼接**，不改变单个段的字节：`analyst` /
//! `chief_of_staff` 额外带「股票分析工作流」段（issue #175）；`subagent` 用更短
//! 的组合；未知 role 按 `analyst` 处理，避免新增 role 悄悄丢掉基础段。
//!
//! ## 版本与 hash
//!
//! [`registry_hash`] 是所有段的 id + 适用 role + 模板正文（按注册顺序）的
//! `sha256`，随 [`PROMPT_REGISTRY_VERSION`] 一起变化。会话链路仍然把
//! **整条渲染结果**的 hash 存进 `ThreadSettings.skills_hash`（见
//! `conversation::sync_session_system`），所以段内容或组合一变，就按既有的
//! "只追加、不改头部"语义注入（T8b）。

use roostbot_store::{Bot, ROLE_ANALYST, ROLE_CHIEF_OF_STAFF};

/// 记忆的两个挂载点（与 `roostbot_tools::fs::composite` 的常量保持一致）。
pub const USER_MEMORY: &str = ".agents/user";
pub const WORKSPACE_MEMORY: &str = ".agents/workspace";
/// 技能内容（只读）。
pub const SKILLS: &str = ".agents/skills";

/// 子代理身份（issue #194 起用于角色化的段组合；不是 `bots.role` 的取值）。
pub const ROLE_SUBAGENT: &str = "subagent";

/// 段注册表的版本。改变段集合 / 顺序 / 适用角色时 +1。
///
/// 它不直接进模型上下文（否则每次发版都会破缓存），只进 [`registry_hash`]：
/// 版本变化让"这一份 system 是哪个组合渲染的"可被观测与断言。
pub const PROMPT_REGISTRY_VERSION: &str = "4";

/// 静态段正文：编译期嵌入，运行时不读磁盘。
///
/// 模板占位符只有三个路径（`{{user_memory}}` / `{{workspace_memory}}` /
/// `{{skills}}`）。新增占位符要在 [`render_template`] 里登记——这是唯一一处
/// 模板引擎逻辑，保持它足够小。
const BASE_TEMPLATE: &str = include_str!("../prompts/base.md");
const RUNTIME_CONTEXT_TEMPLATE: &str = include_str!("../prompts/runtime_context.md");
const CITATION_TEMPLATE: &str = include_str!("../prompts/citation.md");
const OUTPUT_TEMPLATE: &str = include_str!("../prompts/output.md");
/// 股票分析工作流（issue #175）：持仓 → 历史/新闻 → 行情 → 报告的工具顺序与
/// 「空数据不编造」纪律。只加这一段，不重写上面四段的基础提示。
///
/// 文件以空行开头：静态段原样拼接，`output.md` 以单个换行结尾，靠段首空行
/// 与上一段隔开（`base.md` / `runtime_context.md` 用段尾空行达到同样效果）。
const INVESTING_WORKFLOW_TEMPLATE: &str = include_str!("../prompts/investing_workflow.md");

/// 渲染的基础提示（带记忆路径）。等价于"只渲染静态段"。
///
/// 保留这个入口是为了既有调用方与测试：没有 bot / 画像 / 技能时，
/// 就是全部静态段的拼接（`base.md` 四段 + 股票分析工作流段）。
#[must_use]
pub fn base() -> String {
    render_for_role(ROLE_ANALYST, PromptContext::default())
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

/// 渲染一段提示词需要的会话数据。
///
/// 所有字段都可缺席：缺席 = 该段不注入空小节。`Copy` 让注册表的渲染函数
/// 只读借用，不产生所有权噪音。
#[derive(Debug, Clone, Copy, Default)]
pub struct PromptContext<'a> {
    /// 这一轮命中的 bot（`None` = legacy 线程）。
    pub identity: Option<BotIdentity<'a>>,
    /// [`crate::investing_profile::render`] 的输出。
    pub profile: Option<&'a str>,
    /// [`crate::skills_prompt::render_skills_prompt`] 的输出。
    pub skills: Option<&'a str>,
    /// [`crate::runtime_context::render`] 的输出（issue #188）。
    ///
    /// 只含**不随回合变化**的事实；每回合的绝对时间走会话历史里单独追加的
    /// `[System context update]`，不进这条 system（否则头部每回合都要重写）。
    pub runtime: Option<&'a str>,
    /// 子代理的角色段（issue #190）：[`render_subagent_section`] 的输出。
    ///
    /// 只有子代理线程有值（来源是 `settings.metadata.subagent`），普通线程为
    /// `None` → 不注入空段，字节与引入之前一致。
    pub subagent: Option<&'a str>,
}

/// 一个提示词段：注册表里的一行。
///
/// `roles` 为空 = 适用所有 role。role 比较不区分大小写；未知 role（含空串）
/// 按 `analyst` 的适用集合处理。
#[derive(Debug, Clone, Copy)]
pub struct PromptSegment {
    /// 稳定 id：进 [`registry_hash`]，也是日志/测试里的定位符。
    pub id: &'static str,
    /// 适用的 bot role（`analyst` / `chief_of_staff` / `subagent`）。
    pub roles: &'static [&'static str],
    renderer: SegmentRenderer,
}

/// 段的渲染方式。
///
/// 静态模板覆盖"只加一段"的扩展场景；动态变体只服务现有的三个数据段。
#[derive(Debug, Clone, Copy)]
enum SegmentRenderer {
    /// 编译期嵌入的 `.md`，`{{name}}` 占位符替换后原样拼接。
    Template(&'static str),
    /// 名字 + role + persona（issue #57）。
    BotIdentity,
    /// 用户投资画像（issue #26）。
    InvestingProfile,
    /// 技能清单（T7a / T8b）。
    Skills,
    /// 运行时上下文（issue #188）：工作区 + 时区规则 + 记忆索引 + 任务目录。
    RuntimeContext,
    /// 子代理角色段（issue #190）：角色提示词 + 独立工作目录。
    SubAgent,
}

impl PromptSegment {
    /// 纯静态段：**这是新增一段的唯一必要代码**（另加一个 `.md` 文件）。
    const fn template(
        id: &'static str,
        roles: &'static [&'static str],
        template: &'static str,
    ) -> Self {
        Self {
            id,
            roles,
            renderer: SegmentRenderer::Template(template),
        }
    }

    const fn bot_identity() -> Self {
        Self {
            id: "bot_identity",
            roles: &[],
            renderer: SegmentRenderer::BotIdentity,
        }
    }

    const fn investing_profile() -> Self {
        Self {
            id: "investing_profile",
            roles: &[ROLE_ANALYST, ROLE_CHIEF_OF_STAFF],
            renderer: SegmentRenderer::InvestingProfile,
        }
    }

    /// 子代理角色段（issue #190）。`roles` 为空 = 所有组合都尝试渲染，
    /// 真正的开关是数据（`PromptContext::subagent`）：子代理线程才有这一段。
    const fn subagent_role() -> Self {
        Self {
            id: "subagent_role",
            roles: &[],
            renderer: SegmentRenderer::SubAgent,
        }
    }

    const fn runtime_context() -> Self {
        Self {
            id: "runtime_context_data",
            roles: &[],
            renderer: SegmentRenderer::RuntimeContext,
        }
    }

    const fn skills() -> Self {
        Self {
            id: "skills",
            roles: &[ROLE_ANALYST, ROLE_CHIEF_OF_STAFF, ROLE_SUBAGENT],
            renderer: SegmentRenderer::Skills,
        }
    }

    /// 这个 role 是否渲染本段。
    fn applies_to(&self, role: &str) -> bool {
        if self.roles.is_empty() {
            return true;
        }
        let role = role.trim();
        if self
            .roles
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(role))
        {
            return true;
        }
        // 未知 role 按 analyst 的集合处理：新增身份不会悄悄少掉引用/画像段。
        !role_is_known(role)
            && self
                .roles
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(ROLE_ANALYST))
    }

    /// 渲染本段；`None` = 缺席（不写空小节）。
    ///
    /// 动态段自带前导换行，与组件化之前的拼接字节保持一致。
    fn render(&self, context: &PromptContext<'_>) -> Option<String> {
        match self.renderer {
            SegmentRenderer::Template(template) => Some(render_template(template)),
            SegmentRenderer::BotIdentity => {
                context.identity.and_then(render_identity).map(|section| {
                    let mut text = String::with_capacity(section.len() + 1);
                    text.push('\n');
                    text.push_str(&section);
                    text
                })
            }
            SegmentRenderer::InvestingProfile => non_empty(context.profile).map(prepend_newline),
            SegmentRenderer::Skills => {
                // 清单自己带 `## Available Skills` 标题（dsalpha 的分节），这里不再套一层。
                non_empty(context.skills).map(prepend_newline)
            }
            SegmentRenderer::RuntimeContext => non_empty(context.runtime).map(prepend_newline),
            SegmentRenderer::SubAgent => non_empty(context.subagent).map(prepend_newline),
        }
    }

    /// hash 用的内容指纹：模板正文，或动态段的稳定标记。
    fn fingerprint(&self) -> &'static str {
        match self.renderer {
            SegmentRenderer::Template(template) => template,
            SegmentRenderer::BotIdentity => "fn:bot_identity",
            SegmentRenderer::InvestingProfile => "fn:investing_profile",
            SegmentRenderer::Skills => "fn:skills",
            SegmentRenderer::RuntimeContext => "fn:runtime_context_data",
            SegmentRenderer::SubAgent => "fn:subagent_role",
        }
    }
}

/// 段注册表。**顺序就是渲染顺序**，也是契约的一部分。
///
/// 前五段是静态正文（`prompts/*.md`），后面是动态数据。静态段排在前面：
/// 它们逐字节稳定，是前缀缓存最先命中的部分。
pub const SEGMENTS: &[PromptSegment] = &[
    PromptSegment::template("base", &[], BASE_TEMPLATE),
    PromptSegment::template("runtime_context", &[], RUNTIME_CONTEXT_TEMPLATE),
    PromptSegment::template(
        "citation",
        &[ROLE_ANALYST, ROLE_CHIEF_OF_STAFF],
        CITATION_TEMPLATE,
    ),
    PromptSegment::template("output", &[], OUTPUT_TEMPLATE),
    PromptSegment::template(
        "investing_workflow",
        &[ROLE_ANALYST, ROLE_CHIEF_OF_STAFF],
        INVESTING_WORKFLOW_TEMPLATE,
    ),
    PromptSegment::runtime_context(),
    PromptSegment::bot_identity(),
    PromptSegment::subagent_role(),
    PromptSegment::investing_profile(),
    PromptSegment::skills(),
];

/// 按 role 组合段并拼接成**一条** system。
///
/// 同样的 `(role, context)` 永远渲染出同样的字节：不写时间戳、UUID、随机顺序
/// 或每次都会变的内容（前缀缓存的前提）。
#[must_use]
pub fn render_for_role(role: &str, context: PromptContext<'_>) -> String {
    let mut text = String::new();
    for segment in SEGMENTS {
        if !segment.applies_to(role) {
            continue;
        }
        if let Some(section) = segment.render(&context) {
            text.push_str(&section);
        }
    }
    text
}

/// 会话 system 正文 = 按 identity.role 组合的段（基础 → 上下文 → 引用 → 输出 →
/// 身份 → 画像 → 技能）。
///
/// 顺序是契约（issue #57 / #194）：身份紧跟静态段，画像与技能清单在后。拼成
/// **一条** system：头部只有一条 system 是前缀缓存的前提（见
/// `docs/design/prefix-cache.md`）。
///
/// `identity` = 这一轮命中的 bot（`None` = legacy 线程，按 `analyst` 组合且不注入
/// 身份段）；`profile` 是 [`crate::investing_profile::render`] 的输出。任一段缺席
/// 都不注入空小节。
#[must_use]
pub fn render_with_profile(
    identity: Option<BotIdentity<'_>>,
    profile: Option<&str>,
    skills: Option<&str>,
) -> String {
    render_session(identity, profile, None, skills)
}

/// 同上，外加 issue #188 的**运行时上下文段**（工作区 / 时区规则 / 记忆索引 /
/// 任务目录）。
///
/// 会话链路（`conversation::sync_session_system`）用这个入口：`runtime` 是
/// [`crate::runtime_context::render`] 的输出，缺席不注入空小节。
#[must_use]
pub fn render_session(
    identity: Option<BotIdentity<'_>>,
    profile: Option<&str>,
    runtime: Option<&str>,
    skills: Option<&str>,
) -> String {
    render_session_full(identity, profile, runtime, skills, None)
}

/// 同 [`render_session`]，外加 issue #190 的**子代理角色段**（角色提示词 + 独立
/// 工作目录）。
///
/// 子代理线程用这个入口：段的位置固定在 Bot 身份之后、投资画像之前（见
/// [`SEGMENTS`] 的顺序）。传 `None` 与 [`render_session`] 逐字节相同。
#[must_use]
pub fn render_session_full(
    identity: Option<BotIdentity<'_>>,
    profile: Option<&str>,
    runtime: Option<&str>,
    skills: Option<&str>,
    subagent: Option<&str>,
) -> String {
    let role = identity
        .filter(|identity| !identity.name.trim().is_empty())
        .map(|identity| identity.role.trim())
        .filter(|role| !role.is_empty())
        .unwrap_or(ROLE_ANALYST);
    render_for_role(
        role,
        PromptContext {
            identity,
            profile,
            skills,
            runtime,
            subagent,
        },
    )
}

/// 没有 bot 身份时的旧入口（测试与只关心技能清单的调用方）。
#[must_use]
pub fn render(skills: Option<&str>) -> String {
    render_with_profile(None, None, skills)
}

/// 段注册表的内容 hash：`sha256:<hex>`。
///
/// 覆盖版本号、段的 id、适用 role 与模板正文，按注册顺序。动态段的函数实现
/// 不在 hash 里（那是代码版本的事），但它们的**输出**仍会被会话链路整体 hash
/// 后存进 `ThreadSettings.skills_hash`——两者一起保证"段变了就追加、没变不写"。
#[must_use]
pub fn registry_hash() -> String {
    let mut text = String::new();
    text.push_str("prompt-registry:");
    text.push_str(PROMPT_REGISTRY_VERSION);
    for segment in SEGMENTS {
        text.push('\n');
        text.push_str(segment.id);
        text.push('\u{1f}');
        for role in segment.roles {
            text.push_str(role);
            text.push(',');
        }
        text.push('\u{1f}');
        text.push_str(segment.fingerprint());
    }
    crate::skills_prompt::content_hash(&text)
}

fn role_is_known(role: &str) -> bool {
    [ROLE_ANALYST, ROLE_CHIEF_OF_STAFF, ROLE_SUBAGENT]
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(role))
}

fn non_empty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

/// 动态段统一用"一个空行 + 正文 + 行尾换行"接入静态段。
fn prepend_newline(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\n');
    out.push_str(text);
    if !text.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// 替换静态模板里的路径占位符。
///
/// 故意只有字符串替换：没有循环/条件/表达式，模板就是"带路径占位符的正文"。
/// 新增占位符只需在这里加一行，不需要依赖。
fn render_template(template: &str) -> String {
    let text = template
        .replace("{{user_memory}}", USER_MEMORY)
        .replace("{{workspace_memory}}", WORKSPACE_MEMORY)
        .replace("{{skills}}", SKILLS);
    debug_assert!(!text.contains("{{"), "模板占位符未替换: {text}");
    text
}

/// 技能白名单 + 角色预载技能（issue #190）。
///
/// 空白名单 = 全部已启用技能（v1 兼容语义）：此时预载是 no-op —— 往里塞名字会把
/// "全部"意外收窄成"只有这几个"。非空白名单才追加角色声明的技能。
#[must_use]
pub fn merge_role_skills(
    mut whitelist: Vec<String>,
    role: Option<&crate::subagent_roles::RolePreset>,
) -> Vec<String> {
    if whitelist.is_empty() {
        return whitelist;
    }
    if let Some(role) = role {
        for skill in &role.skills {
            if !whitelist.iter().any(|existing| existing == skill) {
                whitelist.push(skill.clone());
            }
        }
    }
    whitelist
}

/// 子代理段（issue #190）：角色提示词 + 独立工作目录。
///
/// 两件事写在同一段里，是因为它们回答的是同一个问题——"这次干活你是谁、在哪儿干"：
///
/// - 角色：角色预设的 `role_prompt`（方法论 / 输出格式 / 禁止编造）；
/// - 工作目录：`.subagents/<sa-xxxxxxxx>`。不给模型这个机会，它会把中间产物
///   丢在父线程的根目录上，父子两条线的文件就混在一起了。
///
/// 两个都缺席 → `None`（不写空段，普通线程字节不变）。
#[must_use]
pub fn render_subagent_section(
    role_prompt: Option<&str>,
    work_dir: Option<&str>,
) -> Option<String> {
    let role_prompt = role_prompt.map(str::trim).filter(|text| !text.is_empty());
    let work_dir = work_dir.map(str::trim).filter(|text| !text.is_empty());
    if role_prompt.is_none() && work_dir.is_none() {
        return None;
    }
    let mut text = String::from("## 你的角色\n");
    if let Some(role_prompt) = role_prompt {
        text.push_str(role_prompt);
        if !role_prompt.ends_with('\n') {
            text.push('\n');
        }
    }
    if let Some(work_dir) = work_dir {
        text.push_str(&format!(
            "你的工作目录是 `{work_dir}`（相对工作区根）。**文件工具的路径就是相对这个目录**的：\
             写 `out.md` 落在 `{work_dir}/out.md`，不要再把 `{work_dir}` 前缀写一遍。\
             中间产物与成品都放这里，不要写到工作区根目录——那是父线程的地方。\n"
        ));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 组件化之前的 `base()` 逐字节快照（issue #194 的字节稳定性锚点）。
    ///
    /// 这是**有意重复**的黄金文本：它不参与渲染，只用来证明四个旧静态段没有被
    /// 后来的段改动。issue #175 的「股票分析工作流」是**追加**的第五个静态段，
    /// 所以这里仍保持旧四段的字节不变，追加关系另有一条测试。
    const LEGACY_BASE: &str = r#"你是 roostbot 的智能体，在一个工作区里替用户做事。

## 你能做什么
- 读写工作区里的文件：`read_file` / `write_file` / `list_dir`（路径都相对工作区根目录）。
- 执行命令或代码（当这个部署配置了执行面时）：`run_command` / `execute_code`。
- 使用已装配的技能：读 `.agents/skills/<name>/SKILL.md` 激活；
  需要按名字取正文时也可以用 `load_skill`。
- 与用户对话；用户可能在任何一轮插话或打断你。

## 你**有**记忆
- `.agents/user`：跨工作区的用户级记忆。用户长期稳定的事实、偏好、做事方式放这里。
- `.agents/workspace`：只属于当前工作区的记忆。只对这件事成立的笔记放这里。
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

    fn identity<'a>(name: &'a str, role: &'a str, persona: &'a str) -> BotIdentity<'a> {
        BotIdentity {
            name,
            role,
            persona,
        }
    }

    /// 旧四段（base / runtime_context / citation / output）仍逐字节等于组件化
    /// 之前的 `base()`：issue #175 只追加段，不改旧正文。
    #[test]
    fn legacy_static_prefix_is_byte_identical_to_the_pre_component_render() {
        let legacy = format!(
            "{}{}{}{}",
            render_template(BASE_TEMPLATE),
            render_template(RUNTIME_CONTEXT_TEMPLATE),
            render_template(CITATION_TEMPLATE),
            render_template(OUTPUT_TEMPLATE),
        );
        assert_eq!(legacy, LEGACY_BASE);
    }

    /// issue #175：工作流段是追加的第五个静态段，位置在 output 之后、动态段之前。
    #[test]
    fn base_appends_the_investing_workflow_after_the_legacy_static_prefix() {
        assert_eq!(
            base(),
            format!("{LEGACY_BASE}{INVESTING_WORKFLOW_TEMPLATE}")
        );
    }

    /// issue #175 验收：段里要有「持仓 → 历史/新闻 → 行情 → 报告」的明确工具顺序，
    /// 以及「空数据不编造 / 工具不可用不是没有 / 搜索不外泄私人信息」的纪律。
    #[test]
    fn investing_workflow_sets_the_tool_order_and_the_no_fabrication_rule() {
        let text = base();
        let order = [
            "portfolio",
            "workspace_history",
            "knowledge_search",
            "news",
            "web_search",
            "get_quote",
            "get_daily_prices",
            "get_market_overview",
            "publish_artifact",
        ];
        let mut previous = 0;
        for tool in order {
            let at = text
                .find(tool)
                .unwrap_or_else(|| panic!("工作流必须提到 {tool}: {text}"));
            assert!(
                at >= previous,
                "工具顺序必须是 持仓 → 历史 → 新闻 → 行情 → 报告，{tool} 出现得太早"
            );
            previous = at;
        }
        assert!(text.contains("空数据不编造"), "{text}");
        assert!(text.contains("未提供"), "缺失数据要明说: {text}");
        assert!(text.contains("工具不可用不是"), "{text}");
        // 不能只认“私人信息”这个名词：提示词一旦改成许可语，断言也不能通过。
        // 同时锁住「公开信息」限定与「不要把 + 受保护内容」的禁令。
        assert!(
            text.contains("只用公开信息"),
            "外部搜索必须限定公开信息: {text}"
        );
        assert!(
            text.contains("不要把持仓数量、成本、画像"),
            "必须明确禁止把持仓 / 成本 / 画像写进 query: {text}"
        );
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
        assert!(!text.contains("{{"), "模板占位符必须全部替换");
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

    /// issue #190：角色段落在身份之后、画像之前；没有角色时不写空段
    /// （普通线程的字节因此不受影响）。
    #[test]
    fn subagent_segment_sits_between_identity_and_profile() {
        let role =
            render_subagent_section(Some("你只做只读检索。"), Some(".subagents/sa-1a2b3c4d"))
                .expect("有内容就该有这一段");
        let text = render_session_full(
            Some(identity("风控分析师", "analyst", "先问仓位")),
            Some("## 用户投资画像\n- 风险偏好：稳健\n"),
            None,
            Some("- review: 审代码"),
            Some(&role),
        );
        let identity_at = text.find("你的身份：风控分析师").expect("身份在");
        let role_at = text.find("## 你的角色").expect("角色在");
        let profile_at = text.find("## 用户投资画像").expect("画像在");
        let skills_at = text.find("- review: 审代码").expect("技能在");
        assert!(
            identity_at < role_at && role_at < profile_at && profile_at < skills_at,
            "顺序必须是 身份 → 子代理角色 → 画像 → 技能清单"
        );
    }

    /// issue #190 第 5 条：子代理段要同时说清"你是谁"和"在哪儿干"。
    #[test]
    fn subagent_section_mentions_role_and_work_dir() {
        let section =
            render_subagent_section(Some("只做只读检索。"), Some(".subagents/sa-1a2b3c4d"))
                .expect("有内容就该有这一段");
        assert!(section.starts_with("## 你的角色"));
        assert!(section.contains("只做只读检索。"));
        assert!(section.contains(".subagents/sa-1a2b3c4d"));
        assert!(section.contains("不要写到工作区根目录"));
    }

    #[test]
    fn subagent_section_is_absent_when_both_parts_are_empty() {
        assert!(render_subagent_section(None, None).is_none());
        assert!(render_subagent_section(Some("   "), Some("")).is_none());
        // 只有目录也要有这一段：目录本身就是"在哪儿干"的事实。
        let dir_only = render_subagent_section(None, Some(".subagents/sa-1")).expect("目录在");
        assert!(dir_only.contains(".subagents/sa-1"));
        // 没有子代理段时，完整渲染与旧入口逐字节一致。
        assert_eq!(
            render_session_full(None, None, None, Some("- a: b"), None),
            render_session(None, None, None, Some("- a: b"))
        );
    }

    /// 验收：同一 bot 换 role，参与拼接的段组合不同。
    #[test]
    fn roles_compose_different_segments() {
        let profile = "## 用户投资画像\n- 风险偏好：稳健\n";
        let skills = "- review: 审代码";
        let analyst = render_with_profile(
            Some(identity("同一助手", "analyst", "同一段 persona")),
            Some(profile),
            Some(skills),
        );
        let subagent = render_with_profile(
            Some(identity("同一助手", "subagent", "同一段 persona")),
            Some(profile),
            Some(skills),
        );
        assert_ne!(analyst, subagent, "role 必须改变段组合");
        assert!(analyst.contains("## 工作方式"), "analyst 有引用规则");
        assert!(
            analyst.contains("## 股票分析工作流"),
            "analyst 有投资工作流段（issue #175）"
        );
        assert!(analyst.contains("## 用户投资画像"), "analyst 有投资画像");
        assert!(!subagent.contains("## 工作方式"), "subagent 不带引用规则");
        assert!(
            !subagent.contains("## 股票分析工作流"),
            "subagent 不带投资工作流；角色方法论走 subagent_role 段"
        );
        assert!(
            !subagent.contains("## 用户投资画像"),
            "subagent 不带投资画像"
        );
        assert!(subagent.contains("## 边界"), "subagent 仍保留输出边界");
        assert!(
            subagent.contains("你的身份：同一助手（subagent）"),
            "身份段按 role 原文渲染"
        );
    }

    /// 两个既有 bot role 的静态段组合仍一致（除身份字段），回归 + 前缀缓存。
    #[test]
    fn existing_roles_keep_the_same_composition() {
        let profile = "## 用户投资画像\n- 风险偏好：稳健\n";
        let analyst = render_with_profile(
            Some(identity("风控分析师", "analyst", "先问仓位")),
            Some(profile),
            Some("- review: 审代码"),
        );
        let cos = render_with_profile(
            Some(identity("值班助手", "chief_of_staff", "先问仓位")),
            Some(profile),
            Some("- review: 审代码"),
        );
        let static_part = base();
        assert!(analyst.starts_with(&static_part));
        assert!(cos.starts_with(&static_part));
        assert_eq!(
            analyst
                .strip_prefix(&static_part)
                .unwrap()
                .replace("风控分析师", "值班助手"),
            cos.strip_prefix(&static_part)
                .unwrap()
                .replace("chief_of_staff", "analyst"),
            "除身份字段外，两个既有 role 的段组合与字节一致"
        );
    }

    /// 未登记的 role 按 analyst 组合，不会静默丢段。
    #[test]
    fn unknown_role_falls_back_to_the_analyst_composition() {
        let profile = "## 用户投资画像\n- 风险偏好：稳健\n";
        let context = PromptContext {
            identity: Some(identity("新助手", "researcher", "")),
            profile: Some(profile),
            skills: Some("- review: 审代码"),
            runtime: None,
            subagent: None,
        };
        let unknown = render_for_role("researcher", context);
        let analyst = render_with_profile(
            Some(identity("新助手", "analyst", "")),
            Some(profile),
            Some("- review: 审代码"),
        );
        assert_eq!(
            unknown.replace("researcher", "analyst"),
            analyst,
            "未知 role 的段组合应与 analyst 相同"
        );
    }

    /// 注册表顺序固定；新增段只能插在显式位置，不能依赖哈希/文件系统顺序。
    #[test]
    fn segment_order_is_the_contract() {
        let ids: Vec<&str> = SEGMENTS.iter().map(|segment| segment.id).collect();
        assert_eq!(
            ids,
            [
                "base",
                "runtime_context",
                "citation",
                "output",
                "investing_workflow",
                "runtime_context_data",
                "bot_identity",
                "subagent_role",
                "investing_profile",
                "skills",
            ]
        );
    }

    /// issue #188：运行时上下文段排在静态段之后、身份之前；缺席不产生字节。
    #[test]
    fn runtime_context_sits_between_static_segments_and_identity() {
        let runtime = "## 当前工作区\n\n- 名称：home\n";
        let text = render_session(
            Some(identity("风控分析师", "analyst", "先问仓位")),
            Some("## 用户投资画像\n- 风险偏好：稳健\n"),
            Some(runtime),
            // 真实调用方传的是 `skills_prompt::render_skills` 的输出，它**自带**
            // `## Available Skills` 标题（见 `SegmentRenderer::Skills` 的注释：
            // 这一层不再套标题）。原来这里传的是裸清单，于是下面"清单在"那条
            // 断言必然 panic —— 是 #188 带进来的、在 main 上就红的断言。
            Some("## Available Skills\n- review: 审代码\n"),
        );
        assert!(text.starts_with(&base()));
        let runtime_at = text.find("## 当前工作区").expect("运行时上下文在");
        let identity_at = text.find("你的身份：").expect("身份在");
        let profile_at = text.find("## 用户投资画像").expect("画像在");
        // 技能段只把清单正文拼进来（`## Available Skills` 标题由
        // `render_skills_prompt` 自己带），所以这里认传给它的正文。
        let skills_at = text.find("- review: 审代码").expect("清单在");
        assert!(
            runtime_at < identity_at && identity_at < profile_at && profile_at < skills_at,
            "顺序必须是 运行时上下文 → 身份 → 画像 → 技能清单"
        );

        // 缺席（None / 空白）不产生任何字节：与 `render_with_profile` 完全一致。
        assert_eq!(
            render_session(None, None, None, Some("- a: b")),
            render_with_profile(None, None, Some("- a: b"))
        );
        assert_eq!(
            render_session(None, None, Some("   "), None),
            render_with_profile(None, None, None)
        );
    }

    #[test]
    fn registry_hash_is_stable_versioned_and_covers_roles() {
        let first = registry_hash();
        assert_eq!(first, registry_hash(), "同注册表必须同 hash");
        assert!(first.starts_with("sha256:"));
        assert_eq!(first.len(), "sha256:".len() + 64);
        // 段内容 / 适用角色 / 顺序都在指纹里：任一处改动都会换 hash。
        let fingerprints: Vec<&str> = SEGMENTS.iter().map(PromptSegment::fingerprint).collect();
        assert!(fingerprints.iter().all(|text| !text.is_empty()));
        assert!(
            SEGMENTS
                .iter()
                .all(|segment| !segment.id.is_empty() && !segment.fingerprint().is_empty())
        );
        assert_eq!(PROMPT_REGISTRY_VERSION, "4");
    }

    /// 模板替换只认三个路径占位符；所有嵌入模板都必须被完整替换。
    #[test]
    fn template_replaces_known_placeholders() {
        let text = render_template("{{user_memory}}|{{workspace_memory}}|{{skills}}");
        assert_eq!(text, format!("{USER_MEMORY}|{WORKSPACE_MEMORY}|{SKILLS}"));
        for template in [
            BASE_TEMPLATE,
            RUNTIME_CONTEXT_TEMPLATE,
            CITATION_TEMPLATE,
            OUTPUT_TEMPLATE,
            INVESTING_WORKFLOW_TEMPLATE,
        ] {
            assert!(
                !render_template(template).contains("{{"),
                "嵌入模板里有未登记的占位符"
            );
        }
    }

    /// 动态段缺席时不注入空小节；present 时以空行分隔。
    #[test]
    fn absent_dynamic_segments_add_no_bytes() {
        let empty = PromptContext::default();
        assert_eq!(render_for_role(ROLE_ANALYST, empty), base());
        let present = PromptContext {
            identity: None,
            profile: Some("## 画像\n"),
            skills: Some("- a: b"),
            runtime: None,
            subagent: None,
        };
        let text = render_for_role(ROLE_ANALYST, present);
        assert!(text.starts_with(&base()));
        assert!(text.contains("\n\n## 画像"), "{text}");
        assert!(text.ends_with("- a: b\n"), "{text}");
    }
}

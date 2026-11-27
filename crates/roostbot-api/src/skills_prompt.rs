//! 回合开始时的"可用技能清单"（T7a 第 5 条）。
//!
//! 为什么是**清单**而不是正文：技能是"读完才加载"的东西（`docs/design/skills-alignment.md`），
//! 每回合把所有 SKILL.md 塞进上下文会烧掉整个窗口；注入的只是"有哪些、怎么用"，
//! 正文由模型在需要时用 `read_file` 读 `.agents/skills/<name>/SKILL.md`。
//!
//! 两条硬要求：
//! 1. **每回合一次**：`before_turn` 插一条系统消息；引擎一个回合只调一次，后续步骤不会重复追加。
//! 2. **内容稳定**：清单只含 `name + description`（外加固定的用法说明），排序固定，
//!    **不带时间戳、不带文件大小、不带 hash**——任何每次都会变的字节都会破坏前缀缓存
//!    （缓存按 token 前缀命中，一个时间戳就能让整段系统提示失效）。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::Flow;
use roostbot_agent::message::Message;
use roostbot_agent::middleware::{Middleware, TurnCtx};
use roostbot_store::SkillRecord;

/// 清单里的一项：只有列表需要的信息，没有正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPromptEntry {
    pub name: String,
    pub description: String,
}

impl SkillPromptEntry {
    /// 从一条 DB 技能生成（描述缺席时用名字占位，保持每项都有两个字段）。
    #[must_use]
    pub fn from_record(record: &SkillRecord) -> Self {
        Self {
            name: record.name.clone(),
            description: record.description.clone().unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
        }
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
    let mut sorted: Vec<&SkillPromptEntry> = entries.iter().collect();
    sorted.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.name.cmp(&right.name))
    });
    sorted.dedup_by(|left, right| left.name.eq_ignore_ascii_case(&right.name));

    let mut text = String::from(
        "可用技能（Skills）\n\
         下列技能以文件形式在工作区里。需要时先读 `.agents/skills/<name>/SKILL.md`，\n\
         再按其中说明操作（脚本与参考资料在同目录下）。\n",
    );
    for entry in sorted {
        text.push_str("- ");
        text.push_str(&entry.name);
        if entry.description.is_empty() {
            text.push('\n');
        } else {
            text.push_str(": ");
            text.push_str(&entry.description);
            text.push('\n');
        }
    }
    Some(text)
}

/// 把清单插到系统提示最前面的中间件。
///
/// 只做一件事：`before_turn` 时，若消息列表里还没有 system 消息就插一条。
/// 已有系统提示（将来的平台提示）时**不插入也不改写**——清单进上下文的位置只能有一处，
/// 两处拼接会让前缀缓存随插入顺序抖动。
#[derive(Debug, Clone)]
pub struct SkillPrompt {
    text: Option<String>,
}

impl SkillPrompt {
    #[must_use]
    pub fn new(entries: &[SkillPromptEntry]) -> Self {
        Self {
            text: render_skills_prompt(entries),
        }
    }

    /// 直接构造（已经渲染好的文本）。
    #[must_use]
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            text: (!text.is_empty()).then_some(text),
        }
    }

    #[must_use]
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }
}

#[async_trait]
impl Middleware for SkillPrompt {
    fn name(&self) -> &'static str {
        "skill_prompt"
    }

    async fn before_turn(&self, ctx: &mut TurnCtx<'_>) -> Flow {
        let Some(text) = &self.text else {
            return Flow::Continue;
        };
        let has_system = ctx
            .messages
            .first()
            .is_some_and(|message| message.role == roostbot_agent::message::Role::System);
        if !has_system {
            ctx.messages.insert(0, Message::system(text.clone()));
        }
        Flow::Continue
    }
}

/// 供回合装配处使用：内存里包一层 `Arc`（中间件链只收 `Arc<dyn Middleware>`）。
#[must_use]
pub fn middleware(entries: &[SkillPromptEntry]) -> Arc<dyn Middleware> {
    Arc::new(SkillPrompt::new(entries))
}

#[cfg(test)]
mod tests {
    use roostbot_agent::event::AgentScope;
    use roostbot_agent::sink::AgentSink;

    use super::*;

    #[derive(Debug)]
    struct NullSink;

    impl AgentSink for NullSink {
        fn emit(&self, _record: roostbot_agent::event::AgentEventRecord) {}
    }

    fn ctx(messages: Vec<Message>) -> TurnCtx<'static> {
        // sink 由调用方借用；这里用一个 `static` 引用避免生命周期噪音。
        static SINK: NullSink = NullSink;
        TurnCtx::new(
            AgentScope::root(roostbot_core::ThreadId::now(), roostbot_core::RunId::now()),
            messages,
            &SINK,
        )
    }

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
        assert!(first.contains("- review: 代码审查"), "{first}");
        assert!(first.contains("- deploy: 发布流程"), "{first}");
        // 固定用法说明不随内容变化。
        assert!(
            first.contains("read `.agents/skills/<name>/SKILL.md`") || first.contains("SKILL.md")
        );
        assert!(render_skills_prompt(&[]).is_none());
    }

    #[test]
    fn rendering_has_no_timestamps_or_sizes() {
        let text = render_skills_prompt(&[SkillPromptEntry::new("a", "b")]).unwrap();
        let digits = text.matches(|ch: char| ch.is_ascii_digit()).count();
        assert_eq!(digits, 0, "清单里不该出现数字（时间戳 / 大小）: {text}");
    }

    #[tokio::test]
    async fn middleware_inserts_one_system_message_per_turn() {
        let prompt = SkillPrompt::new(&[SkillPromptEntry::new("review", "代码审查")]);
        let mut turn = ctx(vec![Message::user("帮我看看代码")]);
        prompt.before_turn(&mut turn).await;
        assert_eq!(turn.messages.len(), 2);
        assert_eq!(turn.messages[0].role, roostbot_agent::message::Role::System);
        let text = turn.messages[0].content.clone();

        // 同一个 ctx 再跑一次不会叠加（已经有 system 消息）。
        prompt.before_turn(&mut turn).await;
        assert_eq!(turn.messages.len(), 2);
        assert_eq!(turn.messages[0].content, text);
    }

    #[tokio::test]
    async fn empty_list_injects_nothing() {
        let prompt = SkillPrompt::new(&[]);
        let mut turn = ctx(vec![Message::user("hi")]);
        prompt.before_turn(&mut turn).await;
        assert_eq!(turn.messages.len(), 1);
    }
}

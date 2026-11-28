//! `load_skill`：按名字把一份技能的**正文**取进上下文。
//!
//! ## 为什么需要它
//!
//! 平台内置技能（`assets/skills/*`）在编译期编进二进制，**不物化**到工作区
//! （见 `roostbot-api::platform_skills` 的模块文档）：模型在 `.agents/skills`
//! 里看不到它们。会话 system 的技能清单只列 `name + description`，不带正文，
//! 所以"清单里有 market-watch、模型却读不到它"是必然的。`read_file` 只能读
//! 工作区里的文件，对内置技能读不到任何东西——必须有一条按名字取正文的工具。
//!
//! ## 解析顺序不在这里
//!
//! 这一层只认识 [`SkillCatalog`] 这个窄接口：说"给我这个名字的正文"，不碰数据库、
//! 不拼工作区路径、不认识内置资产。三层顺序（工作区
//! `.agents/skills/<name>/SKILL.md` → 用户/工作区 DB → 平台内置）、"工作区遮住
//! 用户、用户遮住内置"的作用域规则、以及 `bots.skills` 白名单，全部由实现方
//! （`roostbot-api::skill_catalog`）负责。这样 `roostbot-tools` 不必反向依赖
//! `roostbot-api`（依赖方向是 api → tools），同一条规则也不会在两个 crate 里
//! 各写一遍。
//!
//! ## 为什么返回正文而不是整份 SKILL.md
//!
//! frontmatter（`name` / `description`）是给**清单**看的元数据，不是给模型执行的
//! 指令；正文以 `# 标题` 开头，注入后与 `message_skills` 的临时消息同形。剥离
//! 发生在实现方（磁盘/DB 用 `skills_sync::strip_frontmatter`，内置资产用
//! `PlatformSkill::body`），理由与消息级注入一致：工具输出就是模型读到的正文，
//! 没必要在开头塞一段它读不懂的 YAML。
//!
//! ## 能力门禁
//!
//! [`SkillToolsDeps::unavailable`] 时 [`with_skill_tools`] 原样返回 registry：
//! 没有技能解析能力的宿主（headless / 未装配技能存储）不该广告一条必然失败的
//! 工具。判定点与 `market` 工具同一套（见 [`crate::market`]）。
//!
//! 未知名字**不静默返回空**：统一翻成
//! [`ToolError::NotFound`] 的 `unknown skill: <name>`——模型能据此决定"换个名字"
//! 或者"这个技能确实没有"，而不是把空正文当成技能说明。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::ToolRegistry;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;

/// 工具名。清单、system prompt 与测试共用这一处。
pub const LOAD_SKILL_TOOL: &str = "load_skill";

/// 正文来自哪一层。
///
/// 工具本身不按来源做分支，只把它记进日志、并留给测试断言"解析顺序真的生效"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    /// 工作区 `.agents/skills/<name>/SKILL.md`（含 agent 自装与已物化的 DB 技能）。
    WorkspaceFile,
    /// 用户级 / 工作区级 DB 行（磁盘上没有文件时回源）。
    Database,
    /// 平台内置资产（编译进二进制）。
    Platform,
}

impl SkillSource {
    /// 稳定的小写标签（日志 / 诊断 / 测试断言共用）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceFile => "workspace",
            Self::Database => "database",
            Self::Platform => "platform",
        }
    }
}

/// 一份解析好的技能：**已经剥掉 frontmatter 的正文**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDocument {
    /// 规范名（来自 frontmatter / 目录名，不是调用方输入的原始写法）。
    pub name: String,
    /// 正文（不含 frontmatter）。
    pub body: String,
    /// 来源层。
    pub source: SkillSource,
}

/// 技能正文的解析接口。
///
/// 契约：
/// - 找到 → `Ok(Some(..))`，`body` 已剥掉 frontmatter；
/// - 没有这个名字 → `Ok(None)`（由工具翻成 `unknown skill`）；
/// - 后端故障（存储读失败等）→ `Err`：**不能**伪装成"没有这个技能"，
///   否则模型会把一次存储抖动当成技能不存在。
#[async_trait]
pub trait SkillCatalog: Send + Sync + std::fmt::Debug {
    async fn load(&self, name: &str) -> Result<Option<SkillDocument>, ToolError>;
}

/// `load_skill` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadSkillArgs {
    /// 技能名（清单里的名字；大小写不敏感）。
    pub name: String,
}

/// 按名字加载技能正文的工具。
#[derive(Debug)]
pub struct LoadSkill {
    catalog: Arc<dyn SkillCatalog>,
}

impl LoadSkill {
    #[must_use]
    pub fn new(catalog: Arc<dyn SkillCatalog>) -> Self {
        Self { catalog }
    }
}

#[async_trait]
impl Tool for LoadSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<LoadSkillArgs>(
            LOAD_SKILL_TOOL,
            "按名字加载一份技能的正文（已去掉 frontmatter）。\
             技能清单里标「内置」的技能没有工作区文件，只能用这个工具取；\
             未知名字会明确报错，不会返回空正文。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: LoadSkillArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let name = parsed.name.trim();
        if name.is_empty() {
            return Err(ToolError::InvalidArgs("name 不能为空".to_owned()));
        }
        let document = self
            .catalog
            .load(name)
            .await?
            .ok_or_else(|| ToolError::NotFound(format!("unknown skill: {name}")))?;
        tracing::debug!(
            skill = %document.name,
            source = document.source.as_str(),
            bytes = document.body.len(),
            "load_skill 取到正文"
        );
        Ok(ToolOutput::text(document.body))
    }
}

/// `load_skill` 的装配依赖。唯一的门禁点：`catalog = None` = 没有技能解析能力。
#[derive(Clone, Default)]
pub struct SkillToolsDeps {
    catalog: Option<Arc<dyn SkillCatalog>>,
}

impl SkillToolsDeps {
    /// 技能解析可用：注册 `load_skill`。
    #[must_use]
    pub fn enabled(catalog: Arc<dyn SkillCatalog>) -> Self {
        Self {
            catalog: Some(catalog),
        }
    }

    /// 没有技能解析能力（headless / 无技能存储）：不注册任何工具。
    #[must_use]
    pub const fn unavailable() -> Self {
        Self { catalog: None }
    }

    /// 这次装配是否会注册 `load_skill`。
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.catalog.is_some()
    }
}

/// 把 `load_skill` 注册进一个 registry；能力缺失时原样返回。
#[must_use]
pub fn with_skill_tools(registry: ToolRegistry, deps: SkillToolsDeps) -> ToolRegistry {
    let Some(catalog) = deps.catalog else {
        return registry;
    };
    registry.register(Arc::new(LoadSkill::new(catalog)));
    registry
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use roostbot_core::{RunId, ThreadId};

    use super::*;

    /// 固定文本的假目录：工具只经过 trait，测试不需要数据库或磁盘。
    #[derive(Debug)]
    struct FakeCatalog {
        documents: BTreeMap<String, SkillDocument>,
    }

    #[async_trait]
    impl SkillCatalog for FakeCatalog {
        async fn load(&self, name: &str) -> Result<Option<SkillDocument>, ToolError> {
            Ok(self.documents.get(&name.to_lowercase()).cloned())
        }
    }

    fn catalog() -> Arc<dyn SkillCatalog> {
        let mut documents = BTreeMap::new();
        documents.insert(
            "market-watch".to_owned(),
            SkillDocument {
                name: "market-watch".to_owned(),
                body: "# Market Watch\n\n先取最新报价。\n".to_owned(),
                source: SkillSource::Platform,
            },
        );
        Arc::new(FakeCatalog { documents })
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-test".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    fn tool() -> Arc<dyn Tool> {
        let registry = with_skill_tools(ToolRegistry::new(), SkillToolsDeps::enabled(catalog()));
        registry.get(LOAD_SKILL_TOOL).expect("工具已注册")
    }

    #[test]
    fn unavailable_deps_register_nothing() {
        let registry = with_skill_tools(ToolRegistry::new(), SkillToolsDeps::unavailable());
        assert!(
            registry.get(LOAD_SKILL_TOOL).is_none(),
            "没有技能服务时不能广告 load_skill"
        );
        assert!(registry.is_empty());
        assert!(!SkillToolsDeps::unavailable().is_available());
        let enabled = SkillToolsDeps::enabled(catalog());
        assert!(enabled.is_available());
    }

    #[tokio::test]
    async fn returns_the_body_verbatim() {
        let output = tool()
            .call(&ctx(), serde_json::json!({ "name": "  MARKET-WATCH  " }))
            .await
            .expect("命中");
        // 工具输出就是正文：没有包装、没有 frontmatter、没有附加说明。
        assert_eq!(output.content, "# Market Watch\n\n先取最新报价。\n");
    }

    #[tokio::test]
    async fn unknown_skill_is_an_explicit_error() {
        let err = tool()
            .call(&ctx(), serde_json::json!({ "name": "no-such-skill" }))
            .await
            .expect_err("未知名字必须报错");
        assert!(matches!(&err, ToolError::NotFound(_)), "{err:?}");
        assert!(
            err.to_string().contains("unknown skill: no-such-skill"),
            "错误里要有名字: {err}"
        );
    }

    #[tokio::test]
    async fn blank_name_and_bad_args_are_invalid() {
        let blank = tool()
            .call(&ctx(), serde_json::json!({ "name": "   " }))
            .await
            .expect_err("空名字不合法");
        assert!(matches!(&blank, ToolError::InvalidArgs(_)), "{blank:?}");

        let missing = tool()
            .call(&ctx(), serde_json::json!({}))
            .await
            .expect_err("缺 name 不合法");
        assert!(matches!(&missing, ToolError::InvalidArgs(_)), "{missing:?}");
    }
}

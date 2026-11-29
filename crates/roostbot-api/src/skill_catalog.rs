//! `load_skill` 的技能解析：工作区磁盘 → DB → 平台内置。
//!
//! 与 [`crate::message_skills`] 的分工：
//!
//! - 消息级技能是**用户点名**的注入（一条消息最多 3 个；解析失败整条请求 400）；
//! - 这里是**模型自己**调用的按需读取（一次一个；未知名字是工具错误）。
//!
//! 两者共享"工作区磁盘优先、内置兜底"的判据与同一个
//! [`crate::message_skills::read_from_workspace`]，避免两处对大小写 / 入口文件名
//! 的理解漂移。`load_skill` 多出的一段是 **DB 回源**：工作区里的技能目录是
//! 物化投影，只读工作区、上一轮同步失败、或 agent 删了文件时都可能缺；模型要
//! 正文时直接回源到 `SkillStore` 比读一个空目录可靠。
//!
//! ## 解析顺序
//!
//! 1. 工作区 `<root>/.agents/skills/<name>/SKILL.md`（用户级 + 工作区级 + agent
//!    自装的物化产物都在这里）；
//! 2. 工作区 DB 行 → 用户 DB 行（工作区遮住用户，与 `GET /skills` 同规则）；
//! 3. [`crate::platform_skills`]（编译期内置，不发散到磁盘）。
//!
//! 停用的 DB 行**遮住**同名内置技能（"停用不是不存在"），但正文取不到：工具明确
//! 报 `skill disabled: <name>`，而不是偷偷回退到内置版本——否则用户以为关掉了，
//! 模型却还在按内置技能办事。
//!
//! ## 白名单
//!
//! `allowed` = 这一轮的 `bots.skills`（空 = 不限制）。清单只列白名单内的技能，
//! 工具必须用同一张表：否则模型能读到一个自己在清单里看不见的技能，等于绕过
//! `narrow_tools` 的意图。被白名单排除的名字按"未知"处理（不回显存在性）。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::ToolError;
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_store::SkillStore;

use crate::message_skills::{read_from_workspace, safe_name};
use crate::skills_sync::strip_frontmatter;
use crate::state::AppState;
use roostbot_tools::{SkillCatalog, SkillDocument, SkillSource};

/// 一回合的解析器：绑定身份（user / workspace）、工作区根与技能白名单。
///
/// **每回合现场构造**，不缓存进 `AppState`：它绑定了 `user_id`，跨回合复用会把
/// 一个身份的技能读给另一个（与 `SkillFs` / `CompositeFs` 同一纪律）。
pub(crate) struct ApiSkillCatalog {
    /// 技能归属的主体：bot 身份（`bots.user_id`）优先，legacy 回合退回工作区主人。
    user_id: String,
    workspace_id: WorkspaceId,
    /// 工作区根目录（`.agents/skills` 在它下面）。
    root: PathBuf,
    /// `bots.skills` 白名单；空 = 不限制。
    allowed: Vec<String>,
    /// 直接读 DB 的句柄。
    skills: Arc<dyn SkillStore>,
}

impl std::fmt::Debug for ApiSkillCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiSkillCatalog")
            .field("user_id", &self.user_id)
            .field("workspace_id", &self.workspace_id)
            .field("root", &self.root)
            .field("allowed", &self.allowed)
            .finish_non_exhaustive()
    }
}

impl ApiSkillCatalog {
    pub(crate) fn new(
        state: &AppState,
        user_id: impl Into<String>,
        workspace_id: WorkspaceId,
        root: PathBuf,
        allowed: Vec<String>,
    ) -> Self {
        Self {
            user_id: user_id.into(),
            workspace_id,
            root,
            allowed,
            skills: Arc::clone(&state.stores.skills),
        }
    }

    /// 这一轮的 `bots.skills` 是否允许这个名字（空 = 不限制）。
    fn permits(&self, name: &str) -> bool {
        self.allowed.is_empty()
            || self
                .allowed
                .iter()
                .any(|item| item.eq_ignore_ascii_case(name))
    }

    /// 读工作区文件：命中返回（规范名，已剥 frontmatter 的正文）。
    fn load_workspace_file(&self, name: &str) -> Option<SkillDocument> {
        let (canonical, content) = read_from_workspace(&self.root, name)?;
        Some(SkillDocument {
            name: canonical,
            body: strip_frontmatter(&content).to_owned(),
            source: SkillSource::WorkspaceFile,
        })
    }

    /// 停用的 DB 行遮住同名技能（含已物化的平台文件）。没有停用行则 `Ok(())`。
    ///
    /// 作用域顺序与 [`Self::load_db`] 相同：工作区级停用直接挡住，不落到用户级。
    async fn reject_disabled(&self, name: &str) -> Result<(), ToolError> {
        for scope in [Some(self.workspace_id), None] {
            let record = self
                .skills
                .get(&self.user_id, scope, name)
                .await
                .map_err(|err| ToolError::Failed(format!("读技能失败: {err}")))?;
            let Some(record) = record else {
                continue;
            };
            if !record.enabled {
                return Err(ToolError::NotFound(format!(
                    "skill disabled: {}",
                    record.name
                )));
            }
            return Ok(());
        }
        Ok(())
    }

    /// 回源 DB：先工作区作用域，再用户作用域。
    async fn load_db(&self, name: &str) -> Result<Option<SkillDocument>, ToolError> {
        for scope in [Some(self.workspace_id), None] {
            let record = self
                .skills
                .get(&self.user_id, scope, name)
                .await
                .map_err(|err| ToolError::Failed(format!("读技能失败: {err}")))?;
            let Some(record) = record else {
                continue;
            };
            if !record.enabled {
                // 停用行遮住内置项（与列表的 shadow 规则一致）：明确说停用，
                // 不回退到内置版本。
                return Err(ToolError::NotFound(format!(
                    "skill disabled: {}",
                    record.name
                )));
            }
            return Ok(Some(SkillDocument {
                name: record.name.clone(),
                body: strip_frontmatter(record.entry_content()).to_owned(),
                source: SkillSource::Database,
            }));
        }
        Ok(None)
    }
}

#[async_trait]
impl SkillCatalog for ApiSkillCatalog {
    async fn load(&self, name: &str) -> Result<Option<SkillDocument>, ToolError> {
        let name = name.trim();
        // 名字会变成路径段：不安全的名字不查磁盘，也不回显（与消息级技能同一判据）。
        if !safe_name(name) {
            return Err(ToolError::InvalidArgs(format!(
                "技能名不合法（只允许字母、数字与 . - _）: {name}"
            )));
        }
        if !self.permits(name) {
            return Ok(None);
        }
        // 停用行先于磁盘文件。平台技能物化之后磁盘上总有 SKILL.md，如果先读文件，
        // 用户关掉的同名技能会把内置正文漏给模型。
        self.reject_disabled(name).await?;
        if let Some(document) = self.load_workspace_file(name) {
            return Ok(Some(document));
        }
        if let Some(document) = self.load_db(name).await? {
            return Ok(Some(document));
        }
        Ok(
            crate::platform_skills::get(name).map(|skill| SkillDocument {
                name: skill.name.to_owned(),
                body: skill.body().to_owned(),
                source: SkillSource::Platform,
            }),
        )
    }
}

/// 按线程解析出本回合的解析器；线程 / 工作区读不到时返回 `None`。
///
/// `None` = 这个回合**不注册** `load_skill`（与文件面装配失败的处理一致：
/// 没有工具只是能力缺失，挂到猜测的身份上是越权）。
pub(crate) async fn for_thread(
    state: &AppState,
    thread_id: ThreadId,
    bot_owner: Option<&str>,
    allowed: &[String],
) -> Option<Arc<dyn SkillCatalog>> {
    let thread = match state.stores.thread.load_thread(thread_id).await {
        Ok(thread) => thread,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程失败：本回合不注册 load_skill");
            return None;
        }
    };
    let Some(thread) = thread else {
        tracing::warn!(%thread_id, "线程不存在：本回合不注册 load_skill");
        return None;
    };
    let workspace = match state.stores.workspace.get(thread.workspace_id).await {
        Ok(Some(workspace)) => workspace,
        Ok(None) => {
            tracing::warn!(
                %thread_id,
                workspace = %thread.workspace_id,
                "工作区不存在：本回合不注册 load_skill"
            );
            return None;
        }
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读工作区失败：本回合不注册 load_skill");
            return None;
        }
    };
    let user_id = bot_owner.map_or_else(|| workspace.owner_id.clone(), str::to_owned);
    let root = state.workspace_root(&workspace);
    Some(Arc::new(ApiSkillCatalog::new(
        state,
        user_id,
        workspace.id,
        root,
        allowed.to_vec(),
    )))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use roostbot_core::{Env, Settings};
    use roostbot_protocol::Workspace;
    use roostbot_store::NewSkill;

    use super::*;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!(
                "roostbot-skill-catalog-tests-{}",
                uuid::Uuid::now_v7()
            )),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    async fn fixture(user: &str) -> (AppState, Workspace, PathBuf) {
        let state = AppState::builder(settings(), None).build();
        let workspace = crate::conversation::home_workspace(&state, user);
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let root = state.workspace_root(&workspace);
        (state, workspace, root)
    }

    fn catalog(
        state: &AppState,
        workspace: &Workspace,
        root: &Path,
        allowed: Vec<String>,
    ) -> ApiSkillCatalog {
        ApiSkillCatalog::new(
            state,
            workspace.owner_id.clone(),
            workspace.id,
            root.to_path_buf(),
            allowed,
        )
    }

    /// 第一层：工作区 `.agents/skills/<name>/SKILL.md`，正文剥掉 frontmatter。
    #[tokio::test]
    async fn workspace_file_is_read_first_and_stripped() {
        let (state, workspace, root) = fixture("user-a").await;
        let dir = root.join(".agents/skills/from-workspace");
        std::fs::create_dir_all(&dir).expect("建技能目录");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: from-workspace\ndescription: 工作区版本\n---\n# Workspace Skill\n\n正文。\n",
        )
        .expect("写 SKILL.md");

        let doc = catalog(&state, &workspace, &root, Vec::new())
            .load("FROM-WORKSPACE")
            .await
            .expect("解析成功")
            .expect("命中工作区文件");
        assert_eq!(doc.source, SkillSource::WorkspaceFile);
        assert_eq!(doc.name, "from-workspace", "规范名取磁盘目录名");
        assert!(doc.body.starts_with("# Workspace Skill"), "{:?}", doc.body);
        assert!(
            !doc.body.contains("description:"),
            "正文不能带 frontmatter: {:?}",
            doc.body
        );
    }

    /// 第二层：磁盘上没有文件时回源 DB（工作区作用域先于用户作用域）。
    #[tokio::test]
    async fn db_skill_is_read_when_no_workspace_file() {
        let (state, workspace, root) = fixture("user-a").await;
        state
            .stores
            .skills
            .create(
                NewSkill::new(
                    "user-a",
                    Some(workspace.id),
                    "db-skill",
                    "---\nname: db-skill\ndescription: DB 版本\n---\n# DB Skill\n\n正文。\n",
                )
                .with_description(Some("DB 版本".to_owned())),
            )
            .await
            .expect("建技能");

        let doc = catalog(&state, &workspace, &root, Vec::new())
            .load("db-skill")
            .await
            .expect("解析成功")
            .expect("回源 DB");
        assert_eq!(doc.source, SkillSource::Database);
        assert!(doc.body.starts_with("# DB Skill"), "{:?}", doc.body);
        assert!(!doc.body.contains("description:"));
    }

    /// 第三层：平台内置（没有工作区文件，也没有 DB 行）。
    #[tokio::test]
    async fn platform_skill_is_the_last_layer() {
        let (state, workspace, root) = fixture("user-a").await;
        let doc = catalog(&state, &workspace, &root, Vec::new())
            .load("market-watch")
            .await
            .expect("解析成功")
            .expect("命中内置技能");
        assert_eq!(doc.source, SkillSource::Platform);
        assert_eq!(doc.name, "market-watch");
        assert!(doc.body.starts_with("# Market Watch"), "{:?}", doc.body);
    }

    /// 未知名字返回 `None`（工具层再翻成 `unknown skill: <name>`）。
    #[tokio::test]
    async fn unknown_skill_is_none() {
        let (state, workspace, root) = fixture("user-a").await;
        let result = catalog(&state, &workspace, &root, Vec::new())
            .load("no-such-skill")
            .await
            .expect("不是后端错误");
        assert!(result.is_none());
    }

    /// 停用行遮住内置同名技能：不回退到内置正文。
    #[tokio::test]
    async fn disabled_db_row_shadows_the_platform_skill() {
        let (state, workspace, root) = fixture("user-a").await;
        state
            .stores
            .skills
            .create(NewSkill::new(
                "user-a",
                None,
                "market-watch",
                "---\nname: market-watch\ndescription: 用户版\n---\n# 用户版\n",
            ))
            .await
            .expect("建技能");
        state
            .stores
            .skills
            .update(
                "user-a",
                None,
                "market-watch",
                roostbot_store::SkillPatch {
                    enabled: Some(false),
                    ..roostbot_store::SkillPatch::default()
                },
            )
            .await
            .expect("停用技能");

        let err = catalog(&state, &workspace, &root, Vec::new())
            .load("market-watch")
            .await
            .expect_err("停用必须明确报错");
        assert!(matches!(&err, ToolError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("skill disabled: market-watch"));
    }

    /// 白名单外的名字按"未知"处理：清单里看不见的技能不能从工具绕过去读。
    #[tokio::test]
    async fn whitelist_hides_other_skills() {
        let (state, workspace, root) = fixture("user-a").await;
        let allowed = vec!["chart-annotation".to_owned()];
        let catalog = catalog(&state, &workspace, &root, allowed);
        assert!(
            catalog
                .load("market-watch")
                .await
                .expect("不是后端错误")
                .is_none(),
            "白名单外的技能不能被加载"
        );
        assert!(
            catalog
                .load("chart-annotation")
                .await
                .expect("不是后端错误")
                .is_some(),
            "白名单内的技能照常命中"
        );
    }

    /// 不安全的名字不查磁盘（路径段注入），明确报参数错误。
    #[tokio::test]
    async fn unsafe_name_is_rejected() {
        let (state, workspace, root) = fixture("user-a").await;
        let err = catalog(&state, &workspace, &root, Vec::new())
            .load("../etc/passwd")
            .await
            .expect_err("非法名字");
        assert!(matches!(&err, ToolError::InvalidArgs(_)), "{err:?}");
    }
}

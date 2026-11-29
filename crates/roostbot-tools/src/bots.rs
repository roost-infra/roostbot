//! Bot 与交棒工具：`list_bots` / `create_bot` / `delegate_to_analyst` / `report_to`。
//!
//! 语义（对齐 dsalpha `src/tools/bots/tool.py` 与 `src/tools/secretary/dispatch.py`）：
//!
//! | 工具 | 做什么 | 不做什么 |
//! |---|---|---|
//! | `list_bots` | 列**当前工作区**的 bot（id / name / role / status） | 不跨用户、不跨工作区 |
//! | `create_bot` | 建一个 analyst（name / persona / model / skills） | 不自己校验字段（见下） |
//! | `delegate_to_analyst` | 以目标 bot 的身份起一条子线程，返回 `task_id` | 目标不存在就报错，**不偷偷创建** |
//! | `report_to` | 把结果投回**父线程**的收件箱 | 根线程没有父线程 → 拒绝 |
//!
//! # 为什么这一层只有 trait
//!
//! 工具 crate 不认识数据库、也不认识 HTTP（与 `roostbot-agent` 同一条边界）。bot 的
//! 校验 / 上限 / 归属在工作区那侧只有一份实现（`POST /api/v1/bots` 与 `create_bot`
//! 工具共用），所以这里定义 [`BotDirectory`] / [`BotDelegator`] / [`ThreadReporter`]
//! 三个端口，由宿主（`roostbot-api::bot_tools`）接真实实现。
//!
//! # 交棒是危险动作
//!
//! `delegate_to_analyst` 会消耗额度、产生新会话，按
//! `docs/design/permissions.md` 它属于 `ActionKind::Delegate`，必须能被审批中间件
//! 拦住。**该 kind 目前还没落地**（另一个 agent 在做），所以这里先把工具实现成
//! 普通工具；等 `ActionKind` 进 `ToolSurface`/`ApprovalGate` 后，只需把
//! [`DELEGATE_TOOL`] 归到 `delegate` 一类，不用改这个文件的行为。
//!
//! # 能力门禁
//!
//! 交棒依赖子代理能力：宿主没有接 [`BotDelegator`]（[`BotToolsDeps::delegate`] 为
//! `None`）时**不注册** `delegate_to_analyst`——工具面里没有它，模型就不会试着用。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::subagent::ParentScope;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_core::{BotId, ThreadId, TurnId, WorkspaceId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// 工具名（契约的一部分：`tools_allow` / `tools_deny` 与审批名单按名字匹配）。
pub const LIST_BOTS_TOOL: &str = "list_bots";
pub const CREATE_BOT_TOOL: &str = "create_bot";
pub const DELEGATE_TOOL: &str = "delegate_to_analyst";
pub const REPORT_TO_TOOL: &str = "report_to";

/// 交棒在审批里的动作分类（`ActionKind::Delegate`）。
///
/// 先以常量给出：`docs/design/permissions.md` 的 `ActionKind` 落地后，审批中间件
/// 按这个分类把交棒拦下来；在那之前 `delegate_to_analyst` 是普通工具（见模块文档）。
pub const DELEGATE_ACTION_KIND: &str = "delegate";

// ---------------------------------------------------------------- 宿主端口

/// 本轮的身份：工具自己拿不到用户 / 工作区（`ToolCtx` 只有线程与回合），
/// 所以装配时把它们捕获进来，和 `turn_workspace_fs` 捕获记忆根是同一个做法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotActor {
    pub user_id: String,
    /// 当前线程的工作区。`None` = 这条起跑路径没有工作区（工具退化为"用户的全集"）。
    pub workspace_id: Option<WorkspaceId>,
    pub thread_id: ThreadId,
    /// 当前回合：交棒要用它把子代理挂到父回合上（完成通知按回合归属）。
    pub turn_id: TurnId,
    /// 当前身份（没有 bot 身份的直连回合为 `None`）。
    pub bot_id: Option<BotId>,
}

/// 给模型看的 bot 卡片（只有 id / name / role / status：`BotView` 的其余列对
/// 模型没有用，多给只会烧 token）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotCard {
    pub bot_id: Uuid,
    pub name: String,
    pub role: String,
    pub status: String,
}

/// 建一个 analyst 的最小输入。其余列（runtime / approval / memory_scopes …）
/// 由宿主的同一套创建逻辑补默认值，工具不重复实现。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewAnalyst {
    pub name: String,
    pub persona: String,
    pub model: Option<String>,
    pub skills: Vec<String>,
}

/// 交棒的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegatedTask {
    /// 子代理的短名字（`sa-xxxxxxxx`）：`wait_agent` / `send_message` 用它。
    pub task_id: String,
    /// 子线程 id（父线程可以按它读历史）。
    pub thread_id: ThreadId,
    /// 接活的那个分析师。
    pub bot: String,
}

/// 列 / 建 / 找 bot 的端口。实现必须**只**在 `actor` 的用户与工作区里操作。
#[async_trait]
pub trait BotDirectory: Send + Sync + std::fmt::Debug {
    async fn list(&self, actor: &BotActor) -> Result<Vec<BotCard>, ToolError>;
    async fn create(&self, actor: &BotActor, new: NewAnalyst) -> Result<BotCard, ToolError>;
    /// 按 id 或精确名字找当前工作区的 bot；找不到是 `Ok(None)`（不是错误）。
    async fn find(&self, actor: &BotActor, reference: &str) -> Result<Option<BotCard>, ToolError>;
}

/// 交棒端口：以目标 bot 的身份起子代理线程。宿主没有这个能力就不注册工具。
#[async_trait]
pub trait BotDelegator: Send + Sync + std::fmt::Debug {
    async fn delegate(
        &self,
        actor: &BotActor,
        target: &BotCard,
        task: &str,
        fork_context: bool,
    ) -> Result<DelegatedTask, ToolError>;
}

/// 汇报端口：把一份**结构化**结案报告投回父线程（收件箱 + 落库），返回父线程 id。
///
/// 参数是报告而不是一句字符串（issue #190 第 3 条）：父代理要的是
/// `{summary, artifacts, findings, status}` 四个字段，不是一整段 transcript。
#[async_trait]
pub trait ThreadReporter: Send + Sync + std::fmt::Debug {
    async fn report(
        &self,
        actor: &BotActor,
        report: &roostbot_core::SubAgentReport,
    ) -> Result<ThreadId, ToolError>;
}

/// 注册所需的全部依赖。
#[derive(Debug, Clone)]
pub struct BotToolsDeps {
    pub actor: BotActor,
    pub directory: Arc<dyn BotDirectory>,
    /// `None` = 宿主没有子代理能力 → 不注册 `delegate_to_analyst`。
    pub delegate: Option<Arc<dyn BotDelegator>>,
    pub reporter: Arc<dyn ThreadReporter>,
}

/// 把 bot / 交棒工具注册进一个 registry。
///
/// 注册顺序不影响工具面（`ToolSurface` 按名字排序），但顺序仍按"读 → 写 → 交棒 →
/// 汇报"给出，方便读代码。
#[must_use]
pub fn with_bot_tools(
    registry: roostbot_agent::ToolRegistry,
    deps: BotToolsDeps,
) -> roostbot_agent::ToolRegistry {
    registry.register(Arc::new(ListBots {
        directory: Arc::clone(&deps.directory),
        actor: deps.actor.clone(),
    }));
    registry.register(Arc::new(CreateBot {
        directory: Arc::clone(&deps.directory),
        actor: deps.actor.clone(),
    }));
    if let Some(delegator) = deps.delegate {
        registry.register(Arc::new(DelegateToAnalyst {
            directory: Arc::clone(&deps.directory),
            delegator,
            actor: deps.actor.clone(),
        }));
    }
    registry.register(Arc::new(ReportTo {
        reporter: deps.reporter,
        actor: deps.actor,
    }));
    registry
}

// ---------------------------------------------------------------- list_bots

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ListBotsArgs {}

/// `list_bots`：列当前工作区的 bot。
#[derive(Debug)]
pub struct ListBots {
    directory: Arc<dyn BotDirectory>,
    actor: BotActor,
}

#[async_trait]
impl Tool for ListBots {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ListBotsArgs>(
            LIST_BOTS_TOOL,
            "列出当前工作区的 Bot（id / name / role / status）。交棒前先用它确认目标名字。",
        )
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let bots = self.directory.list(&self.actor).await?;
        let cards: Vec<Value> = bots
            .iter()
            .map(|bot| {
                json!({
                    "bot_id": bot.bot_id,
                    "name": bot.name,
                    "role": bot.role,
                    "status": bot.status,
                })
            })
            .collect();
        let preview = match bots.len() {
            0 => "当前工作区还没有 Bot".to_owned(),
            count => format!("{count} 个 Bot：{}", names(&bots)),
        };
        Ok(ToolOutput {
            content: json!({ "bots": cards, "count": cards.len() }).to_string(),
            preview,
            events: Vec::new(),
            artifact: None,
        })
    }
}

fn names(bots: &[BotCard]) -> String {
    bots.iter()
        .map(|bot| bot.name.as_str())
        .collect::<Vec<_>>()
        .join("、")
}

// --------------------------------------------------------------- create_bot

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct CreateBotArgs {
    /// 名字（1–120 字；同一用户下不能与已有分析师重名）。
    pub name: String,
    /// 它是谁、该怎么干活（进系统提示词的那段）。
    #[serde(default)]
    pub persona: String,
    /// 模型 key；省略 = 跟随线程/目录默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 技能白名单（空 = 全部已启用技能）。
    #[serde(default)]
    pub skills: Vec<String>,
}

/// `create_bot`：建一个 analyst。字段校验与默认值在宿主（与 HTTP 同一套）。
#[derive(Debug)]
pub struct CreateBot {
    directory: Arc<dyn BotDirectory>,
    actor: BotActor,
}

#[async_trait]
impl Tool for CreateBot {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<CreateBotArgs>(
            CREATE_BOT_TOOL,
            "在当前工作区新建一个分析师 Bot（默认角色 analyst），之后可以用 delegate_to_analyst 把活交给它。",
        )
    }

    /// 会写 bot 与变更流：串行，避免同批两次创建互相看不全（重名判定要读全集）。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: CreateBotArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let bot = self
            .directory
            .create(
                &self.actor,
                NewAnalyst {
                    name: parsed.name,
                    persona: parsed.persona,
                    model: parsed.model,
                    skills: parsed.skills,
                },
            )
            .await?;
        Ok(ToolOutput {
            content: json!({
                "bot_id": bot.bot_id,
                "name": bot.name,
                "status": bot.status,
            })
            .to_string(),
            preview: format!("已创建 {}（{}）", bot.name, bot.bot_id),
            events: Vec::new(),
            artifact: None,
        })
    }
}

// -------------------------------------------------------- delegate_to_analyst

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct DelegateArgs {
    /// 目标分析师：`list_bots` 里的 `bot_id` 或**名字**（必须已存在）。
    pub bot: String,
    /// 交给它的任务：目标、边界、完成标准都写清楚。
    pub task: String,
    /// 是否把当前线程的历史一起带过去（默认 false：上下文干净、成本低）。
    #[serde(default)]
    pub fork_context: bool,
}

/// `delegate_to_analyst`：以目标 bot 的身份起子代理线程，返回 `task_id`。
#[derive(Debug)]
pub struct DelegateToAnalyst {
    directory: Arc<dyn BotDirectory>,
    delegator: Arc<dyn BotDelegator>,
    actor: BotActor,
}

#[async_trait]
impl Tool for DelegateToAnalyst {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<DelegateArgs>(
            DELEGATE_TOOL,
            "把一段任务交给当前工作区里已存在的分析师 Bot：以它的身份起一条子线程并后台跑，返回 task_id（用 wait_agent 收结果）。不会替你创建 Bot。",
        )
    }

    /// 会建线程、占子代理槽位：串行，避免同批交棒把并发额度抢爆后互相看不见。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: DelegateArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let task = parsed.task.trim();
        if task.is_empty() {
            return Err(ToolError::InvalidArgs("task 不能为空".to_owned()));
        }
        let reference = parsed.bot.trim();
        if reference.is_empty() {
            return Err(ToolError::InvalidArgs("bot 不能为空".to_owned()));
        }
        // 目标必须**已经存在**：不存在就报错，绝不偷偷创建一个（会悄悄花掉额度）。
        let target = self
            .directory
            .find(&self.actor, reference)
            .await?
            .ok_or_else(|| {
                ToolError::NotFound(format!(
                    "当前工作区没有叫或叫得出这个 id 的分析师: {reference}"
                ))
            })?;
        let task_id = self
            .delegator
            .delegate(&self.actor, &target, task, parsed.fork_context)
            .await?;
        Ok(ToolOutput {
            content: json!({
                "task_id": task_id.task_id,
                "bot": task_id.bot,
                "thread_id": task_id.thread_id.to_string(),
            })
            .to_string(),
            preview: format!("已交给 {}（{}）", task_id.bot, task_id.task_id),
            events: Vec::new(),
            artifact: None,
        })
    }
}

// ---------------------------------------------------------------- report_to

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReportToArgs {
    /// 要汇报的结果（父线程会把它当新输入读到）。
    pub summary: String,
    /// 产物路径（相对工作区根）。子代理写出的文件放这里，父代理据此去取。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// 关键发现（一行一条）。父代理据此决定要不要自己复核。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
}

/// `report_to`：把**结构化**结案报告投回父线程。
///
/// 报告落两处：父线程收件箱（父回合的下一条输入）+ 子代理断点（`report` 列，
/// 父代理可以随时用 `read_agent_report` 再读一次）。形状是 issue #190 第 3 条
/// 的 `{summary, artifacts, findings, status}`。
#[derive(Debug)]
pub struct ReportTo {
    reporter: Arc<dyn ThreadReporter>,
    actor: BotActor,
}

#[async_trait]
impl Tool for ReportTo {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ReportToArgs>(
            REPORT_TO_TOOL,
            "把结案报告结构化地汇报给派你干活的父线程（投到它的收件箱）。summary 是结论正文，artifacts 是你写出的文件路径，findings 是关键发现。这是交给你的任务的收口动作；根会话没有父线程，直接在回复里说。",
        )
    }

    /// 会写收件箱：串行，保持汇报的先后顺序。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: ReportToArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let summary = parsed.summary.trim();
        if summary.is_empty() {
            return Err(ToolError::InvalidArgs("summary 不能为空".to_owned()));
        }
        let report = roostbot_core::SubAgentReport {
            summary: summary.to_owned(),
            artifacts: parsed
                .artifacts
                .into_iter()
                .map(|path| path.trim().to_owned())
                .filter(|path| !path.is_empty())
                .collect(),
            findings: parsed
                .findings
                .into_iter()
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .collect(),
            // 状态由运行层在收口时覆盖（它知道真实终态），这里是子代理自愿声明的。
            status: "completed".to_owned(),
        };
        let parent = self.reporter.report(&self.actor, &report).await?;
        Ok(ToolOutput {
            content: json!({
                "reported_to": parent.to_string(),
                "artifacts": report.artifacts.len(),
                "findings": report.findings.len(),
            })
            .to_string(),
            preview: "已汇报给父线程".to_owned(),
            events: Vec::new(),
            artifact: None,
        })
    }
}

/// 交棒用的父作用域：子代理挂在当前线程 + 当前回合上。
///
/// 单列出来是因为它是"交棒 = 从父回合派生一个新回合"这一句的唯一落点
/// （`ParentScope` 的两个字段都必须来自本轮身份，不能从 `ToolCtx` 猜）。
#[must_use]
pub const fn parent_scope(actor: &BotActor) -> ParentScope {
    ParentScope {
        thread_id: actor.thread_id,
        turn_id: actor.turn_id,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use roostbot_agent::tool::ToolRegistry;
    use roostbot_core::{RunId, ThreadId, TurnId, WorkspaceId};
    use serde_json::json;

    use super::*;

    fn actor() -> BotActor {
        BotActor {
            user_id: "user-a".to_owned(),
            workspace_id: Some(WorkspaceId::now()),
            thread_id: ThreadId::now(),
            turn_id: TurnId::now(),
            bot_id: None,
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    #[derive(Debug, Default)]
    struct FakeDirectory {
        bots: Vec<BotCard>,
        conflict: bool,
        created: Mutex<Vec<NewAnalyst>>,
    }

    impl FakeDirectory {
        fn with_bots(bots: Vec<BotCard>) -> Self {
            Self {
                bots,
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl BotDirectory for FakeDirectory {
        async fn list(&self, _actor: &BotActor) -> Result<Vec<BotCard>, ToolError> {
            Ok(self.bots.clone())
        }

        async fn create(&self, _actor: &BotActor, new: NewAnalyst) -> Result<BotCard, ToolError> {
            if self.conflict {
                return Err(ToolError::Conflict("已有同名 bot".to_owned()));
            }
            if new.name.trim().is_empty() {
                return Err(ToolError::InvalidArgs("名字不能为空".to_owned()));
            }
            self.created
                .lock()
                .expect("记录锁未被毒化")
                .push(new.clone());
            Ok(BotCard {
                bot_id: Uuid::now_v7(),
                name: new.name,
                role: "analyst".to_owned(),
                status: "active".to_owned(),
            })
        }

        async fn find(
            &self,
            _actor: &BotActor,
            reference: &str,
        ) -> Result<Option<BotCard>, ToolError> {
            Ok(self
                .bots
                .iter()
                .find(|bot| bot.bot_id.to_string() == reference || bot.name == reference)
                .cloned())
        }
    }

    #[derive(Debug, Default)]
    struct FakeDelegator {
        calls: Mutex<Vec<(String, String, bool)>>,
        fail: Option<&'static str>,
    }

    #[async_trait]
    impl BotDelegator for FakeDelegator {
        async fn delegate(
            &self,
            _actor: &BotActor,
            target: &BotCard,
            task: &str,
            fork_context: bool,
        ) -> Result<DelegatedTask, ToolError> {
            if let Some(reason) = self.fail {
                return Err(ToolError::Refused(reason.to_owned()));
            }
            self.calls.lock().expect("记录锁未被毒化").push((
                target.name.clone(),
                task.to_owned(),
                fork_context,
            ));
            Ok(DelegatedTask {
                task_id: "sa-0000abcd".to_owned(),
                thread_id: ThreadId::now(),
                bot: target.name.clone(),
            })
        }
    }

    #[derive(Debug, Default)]
    struct FakeReporter {
        summaries: Mutex<Vec<roostbot_core::SubAgentReport>>,
        parent: Option<ThreadId>,
    }

    #[async_trait]
    impl ThreadReporter for FakeReporter {
        async fn report(
            &self,
            _actor: &BotActor,
            report: &roostbot_core::SubAgentReport,
        ) -> Result<ThreadId, ToolError> {
            let Some(parent) = self.parent else {
                return Err(ToolError::Refused("当前线程没有父线程".to_owned()));
            };
            self.summaries
                .lock()
                .expect("记录锁未被毒化")
                .push(report.clone());
            Ok(parent)
        }
    }

    fn card(name: &str, role: &str, status: &str) -> BotCard {
        BotCard {
            bot_id: Uuid::now_v7(),
            name: name.to_owned(),
            role: role.to_owned(),
            status: status.to_owned(),
        }
    }

    fn deps(
        directory: Arc<dyn BotDirectory>,
        delegate: Option<Arc<dyn BotDelegator>>,
    ) -> BotToolsDeps {
        BotToolsDeps {
            actor: actor(),
            directory,
            delegate,
            reporter: Arc::new(FakeReporter {
                parent: Some(ThreadId::now()),
                ..FakeReporter::default()
            }),
        }
    }

    #[tokio::test]
    async fn list_bots_on_an_empty_workspace_says_so() {
        let tool = ListBots {
            directory: Arc::new(FakeDirectory::default()),
            actor: actor(),
        };
        let out = tool.call(&ctx(), json!({})).await.expect("list 应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["bots"], json!([]));
        assert_eq!(body["count"], 0);
        assert!(out.preview.contains("还没有"));
    }

    #[tokio::test]
    async fn list_bots_returns_id_name_role_and_status() {
        let bot = card("研究助手", "analyst", "paused");
        let tool = ListBots {
            directory: Arc::new(FakeDirectory::with_bots(vec![bot.clone()])),
            actor: actor(),
        };
        let out = tool.call(&ctx(), json!({})).await.expect("list 应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["count"], 1);
        assert_eq!(body["bots"][0]["bot_id"], json!(bot.bot_id));
        assert_eq!(body["bots"][0]["name"], "研究助手");
        assert_eq!(body["bots"][0]["role"], "analyst");
        assert_eq!(body["bots"][0]["status"], "paused");
        assert!(out.preview.contains("研究助手"));
    }

    #[tokio::test]
    async fn create_bot_forwards_the_fields_and_reports_the_id() {
        let directory = Arc::new(FakeDirectory::default());
        let tool = CreateBot {
            directory: Arc::clone(&directory) as Arc<dyn BotDirectory>,
            actor: actor(),
        };
        let out = tool
            .call(
                &ctx(),
                json!({"name": " 估值分析师 ", "persona": "只做估值", "model": "alt", "skills": ["dcf"]}),
            )
            .await
            .expect("create 应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["name"], " 估值分析师 ");
        assert_eq!(body["status"], "active");
        let created = directory.created.lock().expect("记录锁未被毒化");
        assert_eq!(created[0].model.as_deref(), Some("alt"));
        assert_eq!(created[0].skills, ["dcf"]);
    }

    #[tokio::test]
    async fn create_bot_propagates_a_name_conflict() {
        let tool = CreateBot {
            directory: Arc::new(FakeDirectory {
                conflict: true,
                ..FakeDirectory::default()
            }),
            actor: actor(),
        };
        let err = tool
            .call(&ctx(), json!({"name": "重名"}))
            .await
            .expect_err("重名应是工具错误");
        assert!(matches!(err, ToolError::Conflict(_)));
    }

    #[tokio::test]
    async fn create_bot_propagates_invalid_fields_from_the_host() {
        let tool = CreateBot {
            directory: Arc::new(FakeDirectory::default()),
            actor: actor(),
        };
        let err = tool
            .call(&ctx(), json!({"name": "   "}))
            .await
            .expect_err("空名字应是工具错误");
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn delegate_to_an_unknown_bot_is_a_tool_error_without_side_effects() {
        let delegator = Arc::new(FakeDelegator::default());
        let tool = DelegateToAnalyst {
            directory: Arc::new(FakeDirectory::default()),
            delegator: Arc::clone(&delegator) as Arc<dyn BotDelegator>,
            actor: actor(),
        };
        let err = tool
            .call(&ctx(), json!({"bot": "不存在", "task": "算一下估值"}))
            .await
            .expect_err("不存在的 bot 应报错");
        assert!(matches!(err, ToolError::NotFound(_)));
        assert!(delegator.calls.lock().expect("记录锁未被毒化").is_empty());
    }

    #[tokio::test]
    async fn delegate_resolves_by_name_and_returns_a_task_id() {
        let target = card("研究员", "analyst", "active");
        let delegator = Arc::new(FakeDelegator::default());
        let tool = DelegateToAnalyst {
            directory: Arc::new(FakeDirectory::with_bots(vec![target])),
            delegator: Arc::clone(&delegator) as Arc<dyn BotDelegator>,
            actor: actor(),
        };
        let out = tool
            .call(
                &ctx(),
                json!({"bot": "研究员", "task": "查最近三年的现金流"}),
            )
            .await
            .expect("交棒应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["task_id"], "sa-0000abcd");
        assert_eq!(body["bot"], "研究员");
        let calls = delegator.calls.lock().expect("记录锁未被毒化");
        assert_eq!(calls[0].0, "研究员");
        assert_eq!(calls[0].1, "查最近三年的现金流");
        assert!(!calls[0].2, "默认不带上下文");
    }

    #[tokio::test]
    async fn delegate_requires_a_target_and_a_task() {
        let tool = DelegateToAnalyst {
            directory: Arc::new(FakeDirectory::default()),
            delegator: Arc::new(FakeDelegator::default()),
            actor: actor(),
        };
        let missing_target = tool.call(&ctx(), json!({"task": "x"})).await.unwrap_err();
        assert!(matches!(missing_target, ToolError::InvalidArgs(_)));
        let blank_task = tool
            .call(&ctx(), json!({"bot": "研究员", "task": "   "}))
            .await
            .unwrap_err();
        assert!(matches!(blank_task, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn report_to_writes_the_structured_report_to_the_parent() {
        let parent = ThreadId::now();
        let reporter = Arc::new(FakeReporter {
            summaries: Mutex::new(Vec::new()),
            parent: Some(parent),
        });
        let tool = ReportTo {
            reporter: Arc::clone(&reporter) as Arc<dyn ThreadReporter>,
            actor: actor(),
        };
        let out = tool
            .call(
                &ctx(),
                json!({
                    "summary": "三年现金流 CAGR 18%",
                    "artifacts": ["reports/600519.md", "  "],
                    "findings": ["毛利率下滑", ""],
                }),
            )
            .await
            .expect("汇报应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["reported_to"], json!(parent.to_string()));
        assert_eq!(body["artifacts"], json!(1));
        assert_eq!(body["findings"], json!(1));
        let reports = reporter.summaries.lock().expect("记录锁未被毒化").clone();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].summary, "三年现金流 CAGR 18%");
        // 空白项在工具里就被丢掉：父代理不该拿到一条空路径。
        assert_eq!(reports[0].artifacts, ["reports/600519.md"]);
        assert_eq!(reports[0].findings, ["毛利率下滑"]);
        assert_eq!(reports[0].status, "completed");
    }

    #[tokio::test]
    async fn report_without_a_parent_thread_is_refused() {
        let tool = ReportTo {
            reporter: Arc::new(FakeReporter::default()),
            actor: actor(),
        };
        let err = tool
            .call(&ctx(), json!({"summary": "结果"}))
            .await
            .expect_err("根会话没有父线程");
        assert!(matches!(err, ToolError::Refused(_)));
    }

    #[test]
    fn delegate_is_not_registered_without_the_subagent_capability() {
        let registry = with_bot_tools(
            ToolRegistry::new(),
            deps(Arc::new(FakeDirectory::default()), None),
        );
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(names, ["create_bot", "list_bots", "report_to"]);
    }

    #[test]
    fn all_four_tools_register_with_the_capability() {
        let registry = with_bot_tools(
            ToolRegistry::new(),
            deps(
                Arc::new(FakeDirectory::default()),
                Some(Arc::new(FakeDelegator::default())),
            ),
        );
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "create_bot",
                "delegate_to_analyst",
                "list_bots",
                "report_to"
            ]
        );
    }

    #[test]
    fn delegate_is_the_dangerous_action_kind() {
        // 审批中间件按名字分类（`ActionKind::Delegate`）时读的就是这两个常量。
        assert_eq!(DELEGATE_TOOL, "delegate_to_analyst");
        assert_eq!(DELEGATE_ACTION_KIND, "delegate");
    }

    #[test]
    fn writes_are_serialised_and_reads_may_run_in_parallel() {
        let directory = Arc::new(FakeDirectory::with_bots(vec![card(
            "a", "analyst", "active",
        )]));
        let delegator = Arc::new(FakeDelegator::default());
        let registry = with_bot_tools(ToolRegistry::new(), deps(directory, Some(delegator)));
        let surface = registry.surface();
        assert!(surface.supports_parallel("list_bots"));
        assert!(!surface.supports_parallel("create_bot"));
        assert!(!surface.supports_parallel("delegate_to_analyst"));
        assert!(!surface.supports_parallel("report_to"));
    }

    #[test]
    fn parent_scope_comes_from_the_actor() {
        let actor = actor();
        let scope = parent_scope(&actor);
        assert_eq!(scope.thread_id, actor.thread_id);
        assert_eq!(scope.turn_id, actor.turn_id);
    }

    #[test]
    fn tool_count_only_grows_with_the_capability() {
        // 防回归：拿掉 delegate 只少一个工具，别的工具不能被顺手删掉。
        let without = with_bot_tools(
            ToolRegistry::new(),
            deps(Arc::new(FakeDirectory::default()), None),
        );
        let equipped = with_bot_tools(
            ToolRegistry::new(),
            deps(
                Arc::new(FakeDirectory::default()),
                Some(Arc::new(FakeDelegator::default())),
            ),
        );
        assert_eq!(equipped.len(), without.len() + 1);
    }
}

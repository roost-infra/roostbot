//! bot / 交棒工具的**装配层**：把 `BotStore`、`SubAgentHub` 与线程收件箱接到
//! `roostbot-tools::bots` 的四个工具上。
//!
//! 三件事只在这里发生：
//!
//! 1. **身份捕获**：`ToolCtx` 只有线程 / 回合，用户与工作区在装配时（`spawn_run`）
//!    才知道，所以 [`attach`] 把它们固定进 [`BotActor`]；
//! 2. **薄包装**：创建走 [`crate::bots_service::create`]——与 `POST /api/v1/bots`
//!    是同一份校验 / 上限 / 归属，工具里没有第二套字段规则；
//! 3. **变更流**：`create_bot` 成功后写一条 `bot_created` 用户级事件（尽力而为），
//!    设置页据此刷新；事件挂在**发生这件事的会话**上（`thread_events.thread_id`）。
//!
//! 交棒的落地点（见 [`AppBotDelegator`]）：把目标 bot 的 id 放进
//! `SubAgentSpec::bot_id`，由 `RealSubAgentSpawner` 落成子线程的 `threads.bot_id`
//! ——模型、工具面、审批档、记忆范围因此都是**目标分析师**的，不是父线程的。
//!
//! 审批：`delegate_to_analyst` 按 `docs/design/permissions.md` 属于
//! `ActionKind::Delegate`。那个 kind 还没落地（另一批在做），所以现在它是普通工具；
//! 落地点在 `roostbot_tools::DELEGATE_ACTION_KIND` / `DELEGATE_TOOL`，接审批时不用
//! 改这里的调用路径。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::subagent::{SubAgentError, SubAgentHub, SubAgentSpec};
use roostbot_agent::tool::{ToolError, ToolRegistry};
use roostbot_core::{BotId, ItemId, ThreadId, TurnId, WorkspaceId};
use roostbot_store::{Bot, InboxKind, NewInboxItem, ThreadEventKind};

use crate::bots_service::{self, BotDraft};
use crate::state::AppState;

/// 工具侧的 bot 上限（与 `GET /bots` 的默认页一致：20 个已是用户级硬上限）。
const LIST_LIMIT: usize = crate::bots_service::MAX_BOTS_PER_USER;

/// `spawn_run` 的**一行接入点**：把四个 bot / 交棒工具挂上。
///
/// - 拿不到本轮身份（线程没有 owner 且没有 bot）→ 原样返回，一个都不注册；
/// - 宿主有子代理能力（`hub`）→ 注册 `delegate_to_analyst`；
/// - `workspace_id` 缺失时工具退化为"这个用户的全集"（与 `GET /bots` 省略
///   `workspace_id` 时同一语义）。
pub(crate) async fn attach(
    registry: ToolRegistry,
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    workspace_id: Option<WorkspaceId>,
    bot: Option<&Bot>,
    hub: &Arc<SubAgentHub>,
) -> ToolRegistry {
    let Some(actor) = actor_of(state, thread_id, turn_id, workspace_id, bot).await else {
        tracing::debug!(%thread_id, "本轮没有可用的用户身份，跳过 bot / 交棒工具");
        return registry;
    };
    let deps = roostbot_tools::BotToolsDeps {
        actor: actor.clone(),
        directory: Arc::new(AppBotDirectory {
            state: state.clone(),
        }),
        delegate: Some(Arc::new(AppBotDelegator {
            hub: Arc::clone(hub),
        })),
        reporter: Arc::new(AppThreadReporter {
            state: state.clone(),
        }),
    };
    let registry = roostbot_tools::with_bot_tools(registry, deps);
    crate::bot_admin_tools::attach(registry, state, &actor)
}

/// 本轮身份。没有 bot 身份时用线程 owner（直连回合也要能建自己的 bot）。
async fn actor_of(
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    workspace_id: Option<WorkspaceId>,
    bot: Option<&Bot>,
) -> Option<roostbot_tools::BotActor> {
    let user_id = match bot {
        Some(bot) => Some(bot.user_id.clone()),
        None => state.stores.thread.owner(thread_id).await.ok().flatten(),
    }?;
    Some(roostbot_tools::BotActor {
        user_id,
        workspace_id,
        thread_id,
        turn_id,
        bot_id: bot.map(|bot| BotId::from_uuid(bot.id)),
    })
}

fn card_of(bot: &Bot) -> roostbot_tools::BotCard {
    roostbot_tools::BotCard {
        bot_id: bot.id,
        name: bot.name.clone(),
        role: bot.role.clone(),
        status: bot.status.as_str().to_owned(),
    }
}

/// bot 的领域错误 → 工具错误。
///
/// 只按**状态码**分类（与 HTTP 面同一套判据），细节里带稳定的 `code`：
/// 模型需要区分"名字被占了"（换个名字）与"存储挂了"（别再试）。
fn map_bot_error(err: &crate::error::bot::BotError) -> ToolError {
    use axum::http::StatusCode;

    let status = err.status();
    let detail = err.detail_json();
    let code = detail
        .get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("bot_error");
    match status {
        StatusCode::BAD_REQUEST => ToolError::InvalidArgs(format!("bot 参数非法（{code}）")),
        StatusCode::NOT_FOUND => ToolError::NotFound(format!("bot 不存在（{code}）")),
        StatusCode::FORBIDDEN => ToolError::Refused(format!("无权操作这个 bot（{code}）")),
        StatusCode::CONFLICT => {
            ToolError::Conflict(format!("bot 冲突（{code}），名字可能已被占用或数量到上限"))
        }
        _ => ToolError::Failed(format!("bot 存储不可用（{code}）")),
    }
}

fn map_subagent_error(err: SubAgentError) -> ToolError {
    match err {
        SubAgentError::Unknown(id) => ToolError::InvalidArgs(format!("未知的子代理: {id}")),
        SubAgentError::Finished(id) => ToolError::Refused(format!("子代理已结束: {id}")),
        SubAgentError::Running(id) => ToolError::Refused(format!("子代理仍在运行: {id}")),
        SubAgentError::Spawn(reason) | SubAgentError::Transport(reason) => {
            ToolError::Failed(reason)
        }
        SubAgentError::Limit { limit } => {
            ToolError::Refused(format!("子代理并发已达上限（limit={limit}）"))
        }
        SubAgentError::Depth { max_depth } => {
            ToolError::Refused(format!("子代理递归深度已达上限（max_depth={max_depth}）"))
        }
    }
}

// ---------------------------------------------------------------- directory

/// `BotDirectory` 的真实实现：全部走 [`crate::bots_service`]。
#[derive(Debug, Clone)]
struct AppBotDirectory {
    state: AppState,
}

#[async_trait]
impl roostbot_tools::BotDirectory for AppBotDirectory {
    async fn list(
        &self,
        actor: &roostbot_tools::BotActor,
    ) -> Result<Vec<roostbot_tools::BotCard>, ToolError> {
        let bots = bots_service::list_in_workspace(
            &self.state,
            &actor.user_id,
            actor.workspace_id.map(|id| id.as_uuid()),
            LIST_LIMIT,
        )
        .await
        .map_err(|err| map_bot_error(&err))?;
        Ok(bots.iter().map(card_of).collect())
    }

    async fn create(
        &self,
        actor: &roostbot_tools::BotActor,
        new: roostbot_tools::NewAnalyst,
    ) -> Result<roostbot_tools::BotCard, ToolError> {
        let mut draft = BotDraft::analyst(new.name, new.persona, new.model, new.skills);
        // 工作区就是这一轮所在的工作区（工具不跨工作区建 bot）。
        draft.workspace_id = actor.workspace_id.map(|id| id.to_string());
        let bot = bots_service::create(&self.state, &actor.user_id, draft)
            .await
            .map_err(|err| map_bot_error(&err))?;
        record_bot_created(&self.state, actor, &bot).await;
        Ok(card_of(&bot))
    }

    async fn find(
        &self,
        actor: &roostbot_tools::BotActor,
        reference: &str,
    ) -> Result<Option<roostbot_tools::BotCard>, ToolError> {
        let bot = bots_service::resolve(
            &self.state,
            &actor.user_id,
            actor.workspace_id.map(|id| id.as_uuid()),
            reference,
        )
        .await
        .map_err(|err| map_bot_error(&err))?;
        Ok(bot.as_ref().map(card_of))
    }
}

/// 变更流：`create_bot` 成功之后写一条 `bot_created`（尽力而为，不拦工具）。
///
/// 真相仍是 bot 行；这条事件只是让设置页 / 前端的用户级 feed 知道"该刷新了"。
/// 事件挂在发起创建的那条会话上（`thread_events.thread_id` 是必填外键）。
async fn record_bot_created(state: &AppState, actor: &roostbot_tools::BotActor, bot: &Bot) {
    crate::conversation::record_thread_event(
        state.stores.user_center.as_ref(),
        &actor.user_id,
        actor.thread_id,
        ThreadEventKind::BotCreated,
        serde_json::json!({
            "bot_id": bot.id,
            "name": bot.name,
            "role": bot.role,
            "workspace_id": bot.workspace_id,
        }),
    )
    .await;
}

// ----------------------------------------------------------------- delegate

/// 交棒：以**目标 bot 的身份**起一条子代理线程。
///
/// 身份落地的唯一一行是 `SubAgentSpec::with_bot_id`——spawner 把它写成
/// `threads.bot_id`（`RealSubAgentSpawner::spawn`），之后这一轮的工具面 / 模型 /
/// 记忆范围全部由 `bot_resolver` 按那个身份解析。`task_id` 就是子代理的短名字，
/// 可以直接喂给 `wait_agent` / `send_message`。
#[derive(Debug, Clone)]
struct AppBotDelegator {
    hub: Arc<SubAgentHub>,
}

#[async_trait]
impl roostbot_tools::BotDelegator for AppBotDelegator {
    async fn delegate(
        &self,
        actor: &roostbot_tools::BotActor,
        target: &roostbot_tools::BotCard,
        task: &str,
        fork_context: bool,
    ) -> Result<roostbot_tools::DelegatedTask, ToolError> {
        if target.status != roostbot_store::BotStatus::Active.as_str() {
            return Err(ToolError::Refused(format!(
                "{} 已暂停，先恢复它再交棒",
                target.name
            )));
        }
        let spec = SubAgentSpec::new(task.to_owned())
            .with_role(target.role.clone())
            // 子线程属于目标 bot：模型、工具面、审批档、记忆范围都按它解析。
            .with_bot_id(BotId::from_uuid(target.bot_id))
            .with_fork_context(fork_context);
        // 父作用域（线程 + 回合）只从本轮身份来，不猜：工具 crate 的
        // `parent_scope` 是这一句的唯一实现。
        let handle = self
            .hub
            .spawn(roostbot_tools::parent_scope(actor), spec)
            .await
            .map_err(map_subagent_error)?;
        Ok(roostbot_tools::DelegatedTask {
            task_id: handle.id,
            thread_id: handle.thread_id,
            bot: target.name.clone(),
        })
    }
}

// ----------------------------------------------------------------- reporter

/// 汇报：投到**父线程**的收件箱（`queue`），父线程的下一个回合边界读到它。
///
/// 为什么是收件箱而不是直接往父线程写 item：写 item 要一个在跑的父 run
/// （`items.run_id` 有外键），父线程多半已经结束了；收件箱是"等它回来再消费"
/// 的那一侧，也正是 thread-inbox 这一层存在的理由。
#[derive(Debug, Clone)]
struct AppThreadReporter {
    state: AppState,
}

#[async_trait]
impl roostbot_tools::ThreadReporter for AppThreadReporter {
    async fn report(
        &self,
        actor: &roostbot_tools::BotActor,
        report: &roostbot_core::SubAgentReport,
    ) -> Result<ThreadId, ToolError> {
        let stored = self
            .state
            .stores
            .thread
            .load(actor.thread_id)
            .await
            .map_err(|err| ToolError::Failed(format!("读当前线程失败: {err}")))?;
        let Some(thread) = stored.thread else {
            return Err(ToolError::Failed("当前线程不存在".to_owned()));
        };
        let Some(parent) = thread.parent_thread_id else {
            return Err(ToolError::Refused(
                "当前线程没有父线程（这是用户会话）；结果直接写在回复里".to_owned(),
            ));
        };
        // issue #190 第 3 条：报告先**落库**（子代理断点的 `report` 列），再投收件箱。
        //
        // 落库在前是刻意的：收件箱是尽力而为的传输层（父线程可能已经结束、行可能被
        // 取消），而报告是父代理随时要能重读的事实。父代理用 `read_agent_report`
        // 读的就是这一份。
        // 报告是父代理随时要能重读的事实，落库失败就是这次汇报失败：让模型重试，
        // 而不是"提示成功、`read_agent_report` 读不到"。
        self.persist_report(actor, report).await?;
        let owner = self
            .state
            .stores
            .thread
            .owner(parent)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| actor.user_id.clone());
        self.state
            .stores
            .inbox
            .append(NewInboxItem {
                id: ItemId::now(),
                thread_id: parent,
                user_id: &owner,
                // queue：父线程的回合边界一次取一条，作为它的下一条输入。
                run_id: None,
                kind: InboxKind::Queue,
                content: &render_report(&report.summary, report),
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .map_err(|err| ToolError::Failed(format!("写入父线程收件箱失败: {err}")))?;
        Ok(parent)
    }
}

impl AppThreadReporter {
    /// 把报告写进这个子代理的断点。**尽力而为**：写不进去不拦汇报。
    ///
    /// 只有登记过的子代理线程才写（交棒 / 用户会话没有断点行）。
    async fn persist_report(
        &self,
        actor: &roostbot_tools::BotActor,
        report: &roostbot_core::SubAgentReport,
    ) -> Result<(), ToolError> {
        let name = match self.state.stores.subagent.by_thread(actor.thread_id).await {
            Ok(Some(record)) => record.name,
            // 没登记 = 不是子代理线程（交棒 / 用户会话）：没有断点可写，不算失败。
            Ok(None) => return Ok(()),
            Err(err) => {
                return Err(ToolError::Failed(format!("回查子代理登记失败: {err}")));
            }
        };
        self.state
            .stores
            .subagent
            .save_checkpoint(&name, roostbot_core::CheckpointWrite::report(report))
            .await
            .map(|_| ())
            .map_err(|err| ToolError::Failed(format!("写子代理报告失败: {err}")))
    }
}

/// 投进父线程收件箱的正文：结论在前，产物与发现在后（读收件箱的父代理一眼能看全）。
fn render_report(summary: &str, report: &roostbot_core::SubAgentReport) -> String {
    let mut text = format!("【子代理汇报】{summary}");
    if !report.artifacts.is_empty() {
        text.push_str("\n产物：");
        for artifact in &report.artifacts {
            text.push_str("\n- ");
            text.push_str(artifact);
        }
    }
    if !report.findings.is_empty() {
        text.push_str("\n发现：");
        for finding in &report.findings {
            text.push_str("\n- ");
            text.push_str(finding);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use roostbot_agent::ToolRegistry;
    use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
    use roostbot_agent::subagent::SubAgentHub;
    use roostbot_agent::tool::{ToolCtx, ToolError};
    use roostbot_core::{BotId, Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::{Thread, Workspace};
    use roostbot_store::{ApprovalMode, BotStatus, NewBot, ROLE_ANALYST, ThreadEventKind};
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog};
    use crate::subagent_spawner::RealSubAgentSpawner;

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {"local": {"base_url": "", "api_key_env": "UNUSED"}},
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    #[derive(Debug, Default)]
    struct EchoModel;

    #[async_trait]
    impl Model for EchoModel {
        async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            Ok(ModelResponse {
                text: Some("收到".to_owned()),
                ..ModelResponse::default()
            })
        }
    }

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: std::env::temp_dir().join(format!("roostbot-bots-{}", Uuid::now_v7())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> AppState {
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        AppState::builder(settings(), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build()
    }

    fn workspace(user: &str) -> Workspace {
        Workspace {
            id: WorkspaceId::now(),
            owner_id: user.to_owned(),
            name: "测试工作区".to_owned(),
            description: None,
            access: roostbot_protocol::workspace::WorkspaceAccess::WorkspaceWrite,
            computer_id: None,
            root_path: String::new(),
            dir_name: format!("ws-{}", Uuid::now_v7()),
            status: roostbot_protocol::workspace::WorkspaceStatus::Ready,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn thread(workspace_id: WorkspaceId, parent: Option<ThreadId>) -> Thread {
        Thread {
            id: ThreadId::now(),
            workspace_id,
            title: Some("会话".to_owned()),
            parent_thread_id: parent,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    async fn seed_thread(state: &AppState, user: &str, thread: &Thread) {
        state
            .stores
            .thread
            .create(thread.clone(), user)
            .await
            .expect("建线程");
    }

    async fn seed_bot(state: &AppState, user: &str, workspace: WorkspaceId, name: &str) -> Bot {
        state
            .stores
            .bots
            .create_bot(NewBot {
                id: Uuid::now_v7(),
                user_id: user.to_owned(),
                workspace_id: Some(workspace.as_uuid()),
                name: name.to_owned(),
                role: ROLE_ANALYST.to_owned(),
                runtime: "harness".to_owned(),
                persona: String::new(),
                avatar: json!({}),
                provider: None,
                model: None,
                skills: Vec::new(),
                tools_allow: Vec::new(),
                tools_deny: Vec::new(),
                approval: ApprovalMode::Auto,
                memory_scopes: Vec::new(),
                status: BotStatus::Active,
                primary_thread_id: None,
                created_by: user.to_owned(),
            })
            .await
            .expect("建 bot")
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

    fn hub(state: &AppState) -> Arc<SubAgentHub> {
        Arc::new(SubAgentHub::new(Arc::new(RealSubAgentSpawner::from_state(
            state.clone(),
        ))))
    }

    async fn registry_for(
        state: &AppState,
        workspace: WorkspaceId,
        thread: ThreadId,
    ) -> ToolRegistry {
        let hub = hub(state);
        attach(
            ToolRegistry::new(),
            state,
            thread,
            TurnId::now(),
            Some(workspace),
            None,
            &hub,
        )
        .await
    }

    #[tokio::test]
    async fn list_bots_is_empty_for_a_fresh_user() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, ws.id, thread.id).await;

        let out = registry
            .get("list_bots")
            .expect("list_bots 应注册")
            .call(&ctx(), json!({}))
            .await
            .expect("list 应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["count"], 0, "{body}");
        assert_eq!(body["bots"], json!([]));
    }

    #[tokio::test]
    async fn create_bot_goes_through_the_same_validation_as_http() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, ws.id, thread.id).await;

        let out = registry
            .get("create_bot")
            .expect("create_bot 应注册")
            .call(
                &ctx(),
                json!({"name": "  估值分析师  ", "persona": "只做估值", "skills": ["dcf"]}),
            )
            .await
            .expect("create 应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["name"], "估值分析师", "名字应被 HTTP 同一套规则 trim");
        assert_eq!(body["status"], "active");

        // 归属：落在这一轮的工作区，role 只能是 analyst。
        let stored = state
            .stores
            .bots
            .bot_for_user(
                "user-a",
                body["bot_id"].as_str().unwrap().parse().expect("uuid"),
            )
            .await
            .unwrap()
            .expect("bot 应存在");
        assert_eq!(stored.workspace_id, Some(ws.id.as_uuid()));
        assert_eq!(stored.role, "analyst");
        assert_eq!(stored.skills, ["dcf"]);
    }

    #[tokio::test]
    async fn create_bot_rejects_an_empty_name() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, ws.id, thread.id).await;

        let err = registry
            .get("create_bot")
            .unwrap()
            .call(&ctx(), json!({"name": "   "}))
            .await
            .expect_err("空名字应是工具错误");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
    }

    #[tokio::test]
    async fn create_bot_rejects_a_duplicate_name() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        seed_bot(&state, "user-a", ws.id, "研究员").await;
        let registry = registry_for(&state, ws.id, thread.id).await;

        let err = registry
            .get("create_bot")
            .unwrap()
            .call(&ctx(), json!({"name": "研究员"}))
            .await
            .expect_err("重名应是工具错误");
        assert!(matches!(err, ToolError::Conflict(_)), "{err:?}");
    }

    #[tokio::test]
    async fn create_bot_writes_a_change_stream_event() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, ws.id, thread.id).await;

        let out = registry
            .get("create_bot")
            .unwrap()
            .call(&ctx(), json!({"name": "研究员"}))
            .await
            .expect("create 应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        let events = state
            .stores
            .user_center
            .list_thread_events("user-a", 0, 50)
            .await
            .expect("读变更流");
        assert_eq!(events.len(), 1, "设置页靠这条事件刷新");
        assert_eq!(events[0].kind, ThreadEventKind::BotCreated);
        assert_eq!(events[0].thread_id, thread.id.to_string());
        assert_eq!(events[0].payload["bot_id"], body["bot_id"]);
        assert_eq!(events[0].payload["name"], "研究员");
    }

    #[tokio::test]
    async fn list_bots_stays_inside_the_workspace() {
        let state = state();
        let mine = workspace("user-a");
        let other = workspace("user-a");
        state.stores.workspace.create(mine.clone()).await.unwrap();
        state.stores.workspace.create(other.clone()).await.unwrap();
        seed_bot(&state, "user-a", mine.id, "本区").await;
        seed_bot(&state, "user-a", other.id, "别的区").await;
        let thread = thread(mine.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, mine.id, thread.id).await;

        let out = registry
            .get("list_bots")
            .unwrap()
            .call(&ctx(), json!({}))
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["count"], 1);
        assert_eq!(body["bots"][0]["name"], "本区");
    }

    #[tokio::test]
    async fn delegate_to_a_missing_bot_is_a_tool_error() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, ws.id, thread.id).await;

        let err = registry
            .get("delegate_to_analyst")
            .expect("交棒工具应注册")
            .call(&ctx(), json!({"bot": "查无此人", "task": "算一下估值"}))
            .await
            .expect_err("不存在的 bot 应报错");
        assert!(matches!(err, ToolError::NotFound(_)), "{err:?}");
        // 没有偷偷创建一个同名 bot。
        assert!(
            state
                .stores
                .bots
                .list_bots("user-a", 50)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delegate_creates_a_child_thread_bound_to_the_target_bot() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let parent = thread(ws.id, None);
        seed_thread(&state, "user-a", &parent).await;
        let target = seed_bot(&state, "user-a", ws.id, "研究员").await;
        let registry = registry_for(&state, ws.id, parent.id).await;

        let out = registry
            .get("delegate_to_analyst")
            .unwrap()
            .call(
                &ctx(),
                json!({"bot": "研究员", "task": "查最近三年的现金流"}),
            )
            .await
            .expect("交棒应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        let task_id = body["task_id"].as_str().expect("task_id");
        assert!(task_id.starts_with("sa-"), "{task_id}");
        assert_eq!(body["bot"], "研究员");

        // 子代理登记存在（内存 store），线程属于目标 bot 且挂在父线程下。
        let record = state
            .stores
            .subagent
            .get(task_id)
            .await
            .unwrap()
            .expect("子代理登记应存在");
        assert_eq!(record.parent_thread_id, parent.id);
        let child = state
            .stores
            .thread
            .load(record.thread_id)
            .await
            .unwrap()
            .thread
            .expect("子线程应存在");
        assert_eq!(child.parent_thread_id, Some(parent.id));
        assert_eq!(child.bot_id, Some(BotId::from_uuid(target.id)));
    }

    #[tokio::test]
    async fn delegate_cannot_reach_another_users_bot() {
        let state = state();
        let mine = workspace("user-a");
        let theirs = workspace("user-b");
        state.stores.workspace.create(mine.clone()).await.unwrap();
        state.stores.workspace.create(theirs.clone()).await.unwrap();
        let foreign = seed_bot(&state, "user-b", theirs.id, "别人的分析师").await;
        let thread = thread(mine.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let registry = registry_for(&state, mine.id, thread.id).await;

        // 按 id 也不行：归属过滤在存储层（bot_for_user）与工作区过滤上。
        let err = registry
            .get("delegate_to_analyst")
            .unwrap()
            .call(
                &ctx(),
                json!({"bot": foreign.id.to_string(), "task": "偷看一下"}),
            )
            .await
            .expect_err("别人的 bot 应报错");
        assert!(matches!(err, ToolError::NotFound(_)), "{err:?}");
    }

    #[tokio::test]
    async fn create_bot_cannot_write_into_another_users_workspace() {
        let state = state();
        let theirs = workspace("user-b");
        state.stores.workspace.create(theirs.clone()).await.unwrap();
        // 线程的 owner 是 user-a，但工作区属于 user-b（越权装配）。
        let thread = thread(theirs.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let hub = hub(&state);
        let registry = attach(
            ToolRegistry::new(),
            &state,
            thread.id,
            TurnId::now(),
            Some(theirs.id),
            None,
            &hub,
        )
        .await;

        let err = registry
            .get("create_bot")
            .unwrap()
            .call(&ctx(), json!({"name": "越权"}))
            .await
            .expect_err("别人的工作区应报错");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
        assert!(
            state
                .stores
                .bots
                .list_bots("user-a", 50)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn report_to_writes_into_the_parent_inbox() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let parent = thread(ws.id, None);
        seed_thread(&state, "user-a", &parent).await;
        let child = thread(ws.id, Some(parent.id));
        seed_thread(&state, "user-a", &child).await;

        let hub = hub(&state);
        let registry = attach(
            ToolRegistry::new(),
            &state,
            child.id,
            TurnId::now(),
            Some(ws.id),
            None,
            &hub,
        )
        .await;

        let out = registry
            .get("report_to")
            .expect("report_to 应注册")
            .call(&ctx(), json!({"summary": "现金流 CAGR 18%"}))
            .await
            .expect("汇报应成功");
        let body: Value = serde_json::from_str(&out.content).expect("JSON");
        assert_eq!(body["reported_to"], json!(parent.id.to_string()));

        let pending = state.stores.inbox.list_pending(parent.id).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, InboxKind::Queue);
        assert!(pending[0].content.contains("现金流 CAGR 18%"));
        assert!(pending[0].content.contains("子代理汇报"));
    }

    #[tokio::test]
    async fn report_to_refuses_a_root_thread() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let root = thread(ws.id, None);
        seed_thread(&state, "user-a", &root).await;
        let registry = registry_for(&state, ws.id, root.id).await;

        let err = registry
            .get("report_to")
            .unwrap()
            .call(&ctx(), json!({"summary": "结果"}))
            .await
            .expect_err("根线程没有父线程");
        assert!(matches!(err, ToolError::Refused(_)), "{err:?}");
    }

    #[tokio::test]
    async fn attach_skips_unknown_identity() {
        let state = state();
        // 线程不存在 → 拿不到 owner → 一个工具都不注册。
        let hub = hub(&state);
        let registry = attach(
            ToolRegistry::new(),
            &state,
            ThreadId::now(),
            TurnId::now(),
            None,
            None,
            &hub,
        )
        .await;
        assert!(registry.is_empty(), "{:?}", registry.specs());
    }

    #[tokio::test]
    async fn delegate_refuses_a_paused_bot() {
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;
        let target = seed_bot(&state, "user-a", ws.id, "摸鱼中").await;
        let mut paused = target.clone();
        paused.status = BotStatus::Paused;
        state
            .stores
            .bots
            .update_bot(paused, "user-a")
            .await
            .unwrap();
        let registry = registry_for(&state, ws.id, thread.id).await;

        let err = registry
            .get("delegate_to_analyst")
            .unwrap()
            .call(&ctx(), json!({"bot": "摸鱼中", "task": "算一下"}))
            .await
            .expect_err("暂停的 bot 不接活");
        assert!(matches!(err, ToolError::Refused(_)), "{err:?}");
    }

    #[tokio::test]
    async fn all_four_tools_are_registered_for_a_known_user() {
        // 与 `attach_skips_unknown_identity` 互补：身份门禁在这里，能力门禁
        // （没有子代理能力就没有 delegate）在工具 crate 里。
        let state = state();
        let ws = workspace("user-a");
        state.stores.workspace.create(ws.clone()).await.unwrap();
        let thread = thread(ws.id, None);
        seed_thread(&state, "user-a", &thread).await;

        let hub = hub(&state);
        let registry = attach(
            ToolRegistry::new(),
            &state,
            thread.id,
            TurnId::now(),
            Some(ws.id),
            None,
            &hub,
        )
        .await;
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "TodoWrite",
                "create_bot",
                "create_room",
                "delegate_to_analyst",
                "list_assignments",
                "list_bots",
                "manage_threads",
                "manage_workspaces",
                "read_own_chat",
                "reply_guest_message",
                "reply_to_comment",
                "report_to",
                "send_bot_message",
                "watch_market"
            ]
        );
    }
}

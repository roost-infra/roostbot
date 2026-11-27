//! 起跑一个回合：准入后的落库 + 引擎执行 + 事件扇出。
//!
//! 从 `routes::threads` 抽出来，让**线程**与**房间**共用同一条执行路径：
//! 房间消息走既有的 thread / turn / item 协议，不另起一套事件流。
//!
//! 分工不变：
//! - `turn` 与 `user_message` 必须在返回 202 之前同步落库（否则紧跟的 GET 会读到旧历史）；
//! - 引擎产生的 item 由单条 mpsc 串行写库，回合结束后写 `TurnFinished`；
//! - 帧走 [`RunHub`] 广播，真相在 items（ADR 0003）。

use std::sync::Arc;
use std::time::Duration;

use roostbot_agent::MiddlewareChain;
use roostbot_agent::engine::{Engine, EngineOutcome};
use roostbot_agent::event::{AgentEventRecord, AgentScope};
use roostbot_agent::message::Message;
use roostbot_agent::middleware::TurnCtx;
use roostbot_agent::model::Model;
use roostbot_agent::sink::AgentSink;
use roostbot_agent::tool::ToolRegistry;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::Item;
use roostbot_protocol::{Notification, Turn, TurnStatus};
use roostbot_store::{
    Bot, HistoryProjection, NewThreadEvent, ProjectionPolicy, ThreadEvent, ThreadEventKind,
    ThreadStore, UserCenterStore,
};
use roostbot_tools::{
    EXECUTE_CODE_TOOL, ExecuteCode, MAX_TIMEOUT_S as CODE_MAX_TIMEOUT_S, RunCommand,
    TOOL_NAME as RUN_COMMAND_TOOL, wait_from_env,
};
use roostbot_wire::WireMapper;
use tokio::sync::mpsc;

use crate::approval_broker::{self, DbApprovalBroker};
use crate::bot_resolver;
use crate::error::ApiError;
use crate::runs::RunHub;
use crate::state::AppState;

/// 把内部事件映射成帧，写进 run 的广播通道；同时把 item 快照送进落库队列。
///
/// 增量（`item_delta`）不落库：落库的是 item 快照，最终 `item_completed` 带全文。
struct HubSink {
    mapper: std::sync::Mutex<WireMapper>,
    hub: RunHub,
    run_id: RunId,
    persist: mpsc::UnboundedSender<Item>,
}

impl AgentSink for HubSink {
    fn emit(&self, record: AgentEventRecord) {
        let frames = self.mapper.lock().expect("映射器锁未被毒化").push(&record);
        for frame in frames {
            if let Some(item) = persistable_item(&frame.notification) {
                // 队列无界且顺序发送；写任务失败只记日志，不影响回合。
                let _ = self.persist.send(item);
            }
            self.hub.emit(self.run_id, frame);
        }
    }
}

/// 哪些通知携带"要落库的 item 快照"。
fn persistable_item(notification: &Notification) -> Option<Item> {
    match notification {
        Notification::ItemStarted { item }
        | Notification::ItemUpdated { item }
        | Notification::ItemCompleted { item } => Some(item.clone()),
        Notification::ItemDelta { .. }
        | Notification::TurnStarted { .. }
        | Notification::TurnCompleted { .. } => None,
    }
}

/// 构造用户的 home 工作区（`ensure_home` 会按用户去重，幂等）。
pub(crate) fn home_workspace(state: &AppState, user_id: &str) -> roostbot_protocol::Workspace {
    let workspace_id = roostbot_core::WorkspaceId::now();
    roostbot_protocol::Workspace {
        id: workspace_id,
        owner_id: user_id.to_owned(),
        name: "home".to_owned(),
        description: None,
        access: roostbot_protocol::workspace::WorkspaceAccess::WorkspaceWrite,
        root_path: state
            .workspace_root(workspace_id)
            .to_string_lossy()
            .into_owned(),
        status: roostbot_protocol::workspace::WorkspaceStatus::Ready,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

/// 写一条**用户级变更流**事件（`GET /users/me/thread-events`）。
///
/// 尽力而为：feed 不是真相（真相是 items，见 ADR 0003），写失败只记日志，
/// 绝不让"事件流没写进去"把一次正常的回合或线程创建变成 500。
///
/// 传 `&dyn UserCenterStore` 而不是 `&AppState`：回合在后台 task 里跑，
/// 那里拿不到 `AppState`（也不该依赖整个状态），只借出需要的那一个存储。
pub(crate) async fn record_thread_event(
    store: &dyn UserCenterStore,
    user_id: &str,
    thread_id: ThreadId,
    kind: ThreadEventKind,
    payload: serde_json::Value,
) {
    let thread = thread_id.to_string();
    let event = NewThreadEvent {
        user_id,
        thread_id: &thread,
        kind,
        payload,
    };
    if let Err(err) = store.record_thread_event(event).await {
        tracing::warn!(%thread_id, error = %err, "线程事件写入失败（变更流尽力而为）");
    }
}

/// 读历史：读 items → 投影成模型消息。
///
/// 线程已由调用方校验通过后幂等创建，这里**不再**创建 ——
/// 模型校验失败（400）的请求不应该在存储里留下空线程。
///
/// 返回 `(历史消息, 本轮 turn.index)`。历史窗口由 [`ProjectionPolicy::default`] 决定。
pub(crate) async fn load_history(
    state: &AppState,
    thread_id: ThreadId,
) -> Result<(Vec<Message>, u32), ApiError> {
    let stored = state.stores.thread.load(thread_id).await?;
    let history = HistoryProjection::project(&stored.items, &ProjectionPolicy::default());
    let turn_index = u32::try_from(stored.turns.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    Ok((history, turn_index))
}

/// 起跑前先把 turn 与用户消息落库（同步 await）。
///
/// 必须在返回 202 **之前**完成：否则紧接着的第二个 POST / GET 可能读到旧历史
/// （第一轮的 user item 还没写入），多轮对话在快节奏客户端上会偶发丢轮。
pub(crate) async fn persist_turn_start(
    state: &AppState,
    thread_id: ThreadId,
    run_id: RunId,
    turn: Turn,
    user_item: Item,
) -> Result<(), ApiError> {
    state
        .stores
        .thread
        .append(thread_id, ThreadEvent::TurnStarted(turn))
        .await?;
    state
        .stores
        .thread
        .append(
            thread_id,
            ThreadEvent::ItemUpserted {
                run_id,
                item: user_item,
            },
        )
        .await?;
    Ok(())
}

/// 起跑一个回合的输入（字段多，打包成一个结构体：`spawn_run` 的签名保持可读，
/// 也避免"参数多到只能靠位置记"的接线错误）。
pub(crate) struct RunStart {
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    /// 已投影好的历史（不含本轮的 user 消息，`prompt` 会追加上去）。
    pub history: Vec<Message>,
    pub prompt: String,
    pub model: Arc<dyn Model>,
    /// 这一轮的身份（批次 6b）；`None` = 没有 bot 层（legacy 行为）。
    pub bot: Option<Bot>,
}

/// 在后台跑一个回合。
///
/// turn 与用户消息已经由 [`persist_turn_start`] 写好；这里只负责：引擎产生的 item
/// 由单条 mpsc 串行写库，回合结束后写 `TurnFinished`，保证 `GET /threads/{id}`
/// 在回合结束时一定能读到完整历史。
pub(crate) fn spawn_run(state: &AppState, start: RunStart) {
    let RunStart {
        thread_id,
        run_id,
        turn_id,
        history,
        prompt,
        model,
        bot,
    } = start;
    // AppState 是句柄（内部全是 Arc）：克隆一份给后台任务，避免整段 spawn 借用 &AppState。
    let state = state.clone();
    // **取消登记**：这是 HTTP 的 `POST …/interrupt` 与后台引擎之间的握手点。
    // 登记发生在返回 202 之前（spawn_run 返回后 handler 才回响应），所以客户端
    // 拿到响应时 interrupt 一定能打到这面 flag；回合结束无论成败都会移除。
    let cancellation = state.cancels.register(thread_id, run_id, turn_id);
    state.runs.create(thread_id, run_id);
    let hub: RunHub = state.runs.clone();
    let admission = state.admission.clone();
    let store: Arc<dyn ThreadStore> = state.stores.thread.clone();
    let user_center: Arc<dyn UserCenterStore> = state.stores.user_center.clone();
    // 审批接线（契约 approvals.md §5/§6）：每个 run 一个 broker，
    // 它知道 thread/run/turn，等待时长由 `ROOSTBOT_APPROVAL_TIMEOUT_SECS` 决定（默认 300s）。
    //
    // 需要审批的工具集合（批次 6b）：由**这一轮的身份**的 `approval` 档决定，
    // `ROOSTBOT_GUARDED_TOOLS` 只在没有 bot 身份时是 fallback
    // （见 `bot_resolver::guarded_tools`）。
    let approvals: Arc<dyn roostbot_store::ApprovalStore> = state.stores.approval.clone();
    // 需要审批的工具集合由**本轮身份**决定（批次 6b）；`ROOSTBOT_GUARDED_TOOLS`
    // 只在没有 bot 身份时是 fallback（见 `bot_resolver::guarded_tools`）。
    let guarded_tools = bot_resolver::guarded_tools(bot.as_ref());
    // `run_command` 在默认 guarded 集合里 → 审批先行；工具内部的命令策略因此
    // 不必再为"含 shell 元字符"拒一次（否则问完又反悔）。
    let run_command_preapproved = guarded_tools
        .iter()
        .any(|prefix| RUN_COMMAND_TOOL.starts_with(prefix.as_str()));
    let approval_timeout = Duration::from_secs(approval_broker::approval_timeout_secs());

    // 身份的三层装配都在**起跑前**算好，后台任务只拿结果：
    // 1. 工具面：在后台任务里**先注册批次 10 的执行面工具**，再按身份的
    //    `tools_allow` / `tools_deny` 过滤（见下方 `narrow_tools`）。
    // 2. 审批档：`ask` / `edits` 需要批，`auto` / `full` 不批（策略仍在工具内生效）。
    let gate = bot_resolver::approval_gate(
        Arc::new(DbApprovalBroker::new(
            approvals,
            thread_id,
            run_id,
            turn_id,
            approval_timeout,
        )),
        bot.as_ref(),
        approval_timeout,
    );
    // 3. 记忆范围：进 `TurnCtx`（v1 只承载，`CompositeFs` 还不按它过滤，见字段文档）。
    let memory_scopes = bot_resolver::memory_scopes(bot.as_ref());

    tokio::spawn(async move {
        // 回合的 turn id 也进 scope：工具要按回合落库（交棒命令的归属）。
        let scope = AgentScope::root(thread_id, run_id).with_turn_id(turn_id);

        // 引擎事件：帧走广播，item 快照走单写队列（保序）。
        let (persist_tx, mut persist_rx) = mpsc::unbounded_channel::<Item>();
        let writer_store = store.clone();
        let writer = tokio::spawn(async move {
            while let Some(item) = persist_rx.recv().await {
                if let Err(err) = writer_store
                    .append(thread_id, ThreadEvent::ItemUpserted { run_id, item })
                    .await
                {
                    tracing::warn!(%run_id, error = %err, "item 落库失败");
                }
            }
        });

        let sink = HubSink {
            mapper: std::sync::Mutex::new(WireMapper::new(scope, turn_id)),
            hub: hub.clone(),
            run_id,
            persist: persist_tx,
        };

        let mut middlewares = MiddlewareChain::new();
        middlewares.push(Arc::new(gate));
        // 工具面（批次 10）：只有配置了执行面才注册 `run_command`。
        let registry = ToolRegistry::new();
        // 交棒等待上限。引擎的工具超时**必须**比它长，否则命令会变成没人收口的孤儿。
        let command_wait = wait_from_env();
        let mut engine_tool_timeout = None;
        // 二次装配用的执行器信息（`narrow_tools` 之后才能生成 SDK）。
        let mut ptc_exec: Option<(
            Arc<dyn roostbot_exec::ExecServer>,
            std::path::PathBuf,
            String,
        )> = None;
        if let Some(exec) = crate::sandbox::turn_exec(&state, thread_id).await {
            // `execute_code` 用同一台执行器，但要先留一份给后面的二次装配。
            let code_server = Arc::clone(&exec.server);
            let code_root = exec.workspace_root.clone();
            let code_cwd = exec.cwd.clone();
            ptc_exec = Some((
                Arc::clone(&code_server),
                code_root.clone(),
                code_cwd.clone(),
            ));

            let mut tool = RunCommand::new(
                exec.server,
                roostbot_policy::ExecPolicy::default(),
                command_wait,
            )
            .with_default_cwd(exec.cwd);
            if let Some(jobs) = state.command_jobs.clone() {
                tool = tool.with_jobs(jobs);
            }
            if run_command_preapproved {
                tool = tool.with_prompt_preapproved();
            }
            registry.register(Arc::new(tool));

            // PTC（批次 13）：先注册"还没接工具面"的实例，等 `narrow_tools` 之后再
            // 用它自己的快照重装配——SDK 只导出**本回合真正允许**的工具。
            let mut code = ExecuteCode::new(code_server, code_root, code_cwd);
            if let Some(runs) = state.ptc_runs.clone() {
                code = code.with_runs(runs);
            }
            registry.register(Arc::new(code));

            // 引擎的工具超时必须同时覆盖交棒等待与 PTC 的最大时长（900s），
            // 否则一段 10 分钟的脚本会先被引擎的 timeout 带走（没人收口账本）。
            let longest = command_wait.max(Duration::from_secs(CODE_MAX_TIMEOUT_S));
            engine_tool_timeout = Some(crate::sandbox::engine_tool_timeout(longest));
        }
        // 子代理工具（批次 6c）：有数据库才装配真实 spawner——内存存储随进程
        // 消亡，"后台子回合"没有可恢复的语义，所以保持占位实现。
        let spawner: Arc<dyn roostbot_agent::SubAgentSpawner> = if state.db.is_some() {
            Arc::new(crate::subagent_spawner::RealSubAgentSpawner::from_state(
                state.clone(),
            ))
        } else {
            Arc::new(crate::subagent_spawner::FakeSubAgentSpawner)
        };
        let subagents = Arc::new(roostbot_agent::SubAgentHub::new(spawner));
        let registry = roostbot_tools::with_subagent_tools(registry, subagents);
        // 身份的 `tools_allow` / `tools_deny` 作用在最终注册表上（批次 6b）。
        let toolset = bot_resolver::narrow_tools(bot.as_ref(), registry);

        // PTC 的二次装配：只有 `execute_code` 还在工具面里时才重装配（被 deny 就不装）。
        if toolset.get(EXECUTE_CODE_TOOL).is_some()
            && let Some((server, root, cwd)) = ptc_exec
        {
            let surface = toolset.surface();
            let mut code = ExecuteCode::new(server, root, cwd).with_surface(surface);
            if let Some(runs) = state.ptc_runs.clone() {
                code = code.with_runs(runs);
            }
            toolset.register(Arc::new(code));
        }
        let mut engine = Engine::new(model, Arc::new(toolset), middlewares, 4);
        // 取消接线：这是「点了停止没反应」的根因——之前这里没有把 flag 交给引擎。
        engine = engine.with_cancellation(cancellation);
        if let Some(timeout) = engine_tool_timeout {
            engine = engine.with_tool_timeout(timeout);
        }

        let mut messages = history;
        messages.push(Message::user(prompt));

        let result = {
            let mut ctx = TurnCtx::new(scope, messages, &sink).with_memory_scopes(memory_scopes);
            engine.run(&mut ctx).await
        };

        // 关闭写入端并等写任务排空，再写终态：顺序反过来会让 GET 看到半截历史。
        drop(sink);
        let _ = writer.await;

        let status = match &result {
            Ok(EngineOutcome::Completed { .. }) => TurnStatus::Completed,
            Ok(EngineOutcome::Stopped { .. }) => TurnStatus::Cancelled,
            Ok(EngineOutcome::Interrupted { .. }) => TurnStatus::Interrupted,
            Err(_) => TurnStatus::Failed,
        };
        if let Err(err) = store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status,
                },
            )
            .await
        {
            tracing::warn!(%run_id, error = %err, "回合终态未落库");
        }

        // 变更流："回合结束"（用户级 feed 的写入点之一）。
        // 归属从线程读：`spawn_run` 的调用方（回合 / 房间 / 私信）不一定带着 user_id，
        // 而 `threads.user_id` 才是权威。
        match store.owner(thread_id).await {
            Ok(Some(user_id)) => {
                record_thread_event(
                    user_center.as_ref(),
                    &user_id,
                    thread_id,
                    ThreadEventKind::TurnFinished,
                    serde_json::json!({
                        "run_id": run_id.to_string(),
                        "turn_id": turn_id.to_string(),
                        "status": status,
                    }),
                )
                .await;
            }
            Ok(None) => tracing::warn!(%thread_id, "回合结束但线程没有 owner，跳过变更流"),
            Err(err) => tracing::warn!(%thread_id, error = %err, "读线程 owner 失败，跳过变更流"),
        }

        match &result {
            Ok(outcome) => tracing::info!(%run_id, ?outcome, "回合结束"),
            Err(err) => tracing::warn!(%run_id, error = %err, "回合失败"),
        }

        // 回合已到终态：取消登记可以摘掉（interrupt 之后再来会查存储回 200 finished）。
        state.cancels.remove(run_id);

        // 归还准入槽位，并给在途订阅者一点时间收完尾巴。
        admission.release_turn(run_id);
        hub.retire_later(run_id);
    });
}

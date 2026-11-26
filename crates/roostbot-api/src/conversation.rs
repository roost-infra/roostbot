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
use roostbot_agent::builtin::ApprovalGate;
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
use roostbot_store::{HistoryProjection, ProjectionPolicy, ThreadEvent, ThreadStore};
use roostbot_tools::{RunCommand, TOOL_NAME as RUN_COMMAND_TOOL, wait_from_env};
use roostbot_wire::WireMapper;
use tokio::sync::mpsc;

use crate::approval_broker::{self, DbApprovalBroker};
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

/// 在后台跑一个回合。
///
/// turn 与用户消息已经由 [`persist_turn_start`] 写好；这里只负责：引擎产生的 item
/// 由单条 mpsc 串行写库，回合结束后写 `TurnFinished`，保证 `GET /threads/{id}`
/// 在回合结束时一定能读到完整历史。
pub(crate) fn spawn_run(
    state: &AppState,
    thread_id: ThreadId,
    run_id: RunId,
    turn_id: TurnId,
    history: Vec<Message>,
    prompt: String,
    model: Arc<dyn Model>,
) {
    // AppState 是句柄（内部全是 Arc）：克隆一份给后台任务，避免整段 spawn 借用 &AppState。
    let state = state.clone();
    state.runs.create(thread_id, run_id);
    let hub: RunHub = state.runs.clone();
    let admission = state.admission.clone();
    let store: Arc<dyn ThreadStore> = state.stores.thread.clone();
    // 审批接线（契约 approvals.md §5/§6）：每个 run 一个 broker，
    // 它知道 thread/run/turn，等待时长由 `ROOSTBOT_APPROVAL_TIMEOUT_SECS` 决定
    // （默认 300s），guarded 工具集合由 `ROOSTBOT_GUARDED_TOOLS` 决定。
    let approvals: Arc<dyn roostbot_store::ApprovalStore> = state.stores.approval.clone();
    let guarded_tools = approval_broker::guarded_tools_from_env();
    // `run_command` 在默认 guarded 集合里 → 审批先行；工具内部的命令策略因此
    // 不必再为"含 shell 元字符"拒一次（否则问完又反悔）。
    let run_command_preapproved = guarded_tools
        .iter()
        .any(|prefix| RUN_COMMAND_TOOL.starts_with(prefix.as_str()));
    let approval_timeout = Duration::from_secs(approval_broker::approval_timeout_secs());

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

        let broker = Arc::new(DbApprovalBroker::new(
            approvals,
            thread_id,
            run_id,
            turn_id,
            approval_timeout,
        ));
        let mut middlewares = MiddlewareChain::new();
        middlewares.push(Arc::new(
            ApprovalGate::new(broker, guarded_tools).with_timeout_secs(approval_timeout.as_secs()),
        ));
        // 工具面（批次 10）：只有配置了执行面才注册 `run_command`。
        // 没 provider 的部署给模型一个必然失败的工具，比没有这个工具更糟。
        let registry = ToolRegistry::new();
        // 交棒等待上限。引擎的工具超时**必须**比它长：否则 `timeout` 会在工具
        // 内部到达等待上限之前把整个工具 future 丢掉，命令变成"没人收口的孤儿"，
        // 模型只看到一个 Timeout。留 60 秒给审批之后的收尾。
        let command_wait = wait_from_env();
        let mut engine_tool_timeout = None;
        if let Some(exec) = crate::sandbox::turn_exec(&state, thread_id).await {
            let mut tool = RunCommand::new(
                exec.server,
                roostbot_policy::ExecPolicy::default(),
                command_wait,
            )
            .with_default_cwd(exec.cwd);
            if let Some(jobs) = state.command_jobs.clone() {
                tool = tool.with_jobs(jobs);
            }
            // `run_command` 在默认 guarded 集合里：`ApprovalGate` 已经在
            // `before_tool` 问过人，工具不必再为"含 shell 元字符"拒一次
            // （否则 `ls -la | head` 这种正常命令永远跑不了）。
            if run_command_preapproved {
                tool = tool.with_prompt_preapproved();
            }
            registry.register(Arc::new(tool));
            engine_tool_timeout = Some(crate::sandbox::engine_tool_timeout(command_wait));
        }
        let mut engine = Engine::new(model, Arc::new(registry), middlewares, 4);
        if let Some(timeout) = engine_tool_timeout {
            engine = engine.with_tool_timeout(timeout);
        }

        let mut messages = history;
        messages.push(Message::user(prompt));

        let result = {
            let mut ctx = TurnCtx::new(scope, messages, &sink);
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

        match &result {
            Ok(outcome) => tracing::info!(%run_id, ?outcome, "回合结束"),
            Err(err) => tracing::warn!(%run_id, error = %err, "回合失败"),
        }

        // 归还准入槽位，并给在途订阅者一点时间收完尾巴。
        admission.release_turn(run_id);
        hub.retire_later(run_id);
    });
}

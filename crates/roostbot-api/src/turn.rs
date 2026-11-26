//! 起一个回合：**HTTP 与 worker 共用**的唯一入口。
//!
//! `POST /threads/{id}/messages` 与自动化的 `automation_fire` 都走
//! [`start_turn`]：模型校验、工作区归属、并发准入、历史投影、落库与后台引擎
//! 只有一套实现。否则两处各写一份，迟早出现"接口能发、定时任务不能发"的漂移。
//!
//! 边界：本函数只负责**接受**回合（202 / job 成功），引擎在后台跑；
//! 调用方拿到的 `run_id` 可以用来查状态或订阅 SSE。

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
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Notification, Thread, Turn, TurnStatus};
use roostbot_store::{HistoryProjection, ProjectionPolicy, ThreadEvent, ThreadStore};
use roostbot_wire::WireMapper;
use tokio::sync::mpsc;

use crate::approval_broker::{self, DbApprovalBroker};
use crate::auth::{Principal, plan_tier};
use crate::catalog::CatalogError;
use crate::error::ApiError;
use crate::runs::RunHub;
use crate::state::AppState;

/// 起回合的输入。`model` 只在**首次**发消息时生效；线程选定后不可更改。
#[derive(Debug, Clone)]
pub struct StartTurn {
    pub thread_id: ThreadId,
    pub user_id: String,
    pub prompt: String,
    pub model: Option<String>,
}

/// 已接受的回合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartedTurn {
    pub run_id: RunId,
    pub turn_id: TurnId,
}

/// 接受一个回合：校验 → 准入 → 落 turn/user item → 后台跑引擎。
///
/// 失败时**不**留下线程或 run：模型校验、准入、历史读取都在写库之前；
/// 唯一的例外是 `begin_run` 赢下后存储抖动，此时会归还准入槽位再返回错误。
pub async fn start_turn(state: &AppState, request: StartTurn) -> Result<StartedTurn, ApiError> {
    let StartTurn {
        thread_id,
        user_id,
        prompt,
        model,
    } = request;
    let run_id = RunId::now();
    let requested = model.and_then(|model| {
        let model = model.trim();
        (!model.is_empty()).then(|| model.to_owned())
    });

    // 先读线程设置：线程可能还不存在（首次发消息），NotFound 视为新建。
    // 模型校验失败（400）不该建线程，所以 create 放到校验之后。
    let stored_thread = match state.stores.thread.load(thread_id).await {
        Ok(stored) => stored.thread,
        Err(roostbot_store::StoreError::NotFound(_)) => None,
        Err(err) => return Err(err.into()),
    };
    let current = stored_thread
        .as_ref()
        .and_then(|thread| thread.settings.model.clone());

    // 模型一旦选定就不可改：换模型 = 新线程（上下文语义不同）。
    if let (Some(current), Some(requested)) = (&current, &requested)
        && current != requested
    {
        return Err(ApiError::ModelImmutable {
            thread_id,
            current: current.clone(),
            requested: requested.clone(),
        });
    }

    // 校验顺序与契约 §4 一致：存在 → visible → tier → provider key。
    let selected = requested
        .or(current.clone())
        .unwrap_or_else(|| state.catalog.default_key().to_owned());
    let principal = Principal {
        user_id: user_id.clone(),
    };
    let plan = plan_tier(state.stores.user.as_ref(), &principal).await;
    let resolved = state
        .catalog
        .resolve_for(&selected, plan)
        .map_err(|err| model_unavailable(&selected, &err))?;
    let model: Arc<dyn Model> = state.model_factory.build(&resolved).map_err(|err| {
        tracing::error!(model = %selected, error = %err, "模型构造失败");
        // 契约 §4：构造失败要标记不可用，下一次列表可见。
        state.mark_model_unavailable(&selected);
        ApiError::ModelInitFailed {
            model: selected.clone(),
            reason: err.to_string(),
        }
    })?;

    // 线程挂在用户的 home 工作区下：线程级设置（模型）与工作区级资源
    // （文件、MCP）从此有共同的归属。
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(state, &user_id))
        .await?;

    // 校验通过后才建线程，并把选中的模型写进线程设置（两种存储都落库）。
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: home.id,
                title: None,
                parent_thread_id: None,
                settings: ThreadSettings {
                    model: Some(selected.clone()),
                },
                updated_at: String::new(),
            },
            &user_id,
        )
        .await?;

    match state.stores.thread.begin_run(thread_id, run_id).await {
        Ok(()) => {}
        Err(roostbot_store::StoreError::Conflict(_)) => {
            return Err(ApiError::TurnInProgress { thread_id });
        }
        Err(err) => return Err(err.into()),
    }
    // 赢下并发准入后才落模型：输掉 409 的请求不该改线程的设置。
    if current.as_deref() != Some(selected.as_str()) {
        state
            .stores
            .thread
            .set_settings(
                thread_id,
                ThreadSettings {
                    model: Some(selected.clone()),
                },
            )
            .await?;
    }

    state.admission.try_acquire_turn(run_id).map_err(|err| {
        // admission 失败：把刚抢到的 run 放掉，否则这个线程会被永久锁住。
        ApiError::from(err)
    })?;

    // 读历史放在准入之后：429 的请求不应该碰存储。
    let (history, turn_index) = match load_history(state, thread_id).await {
        Ok(prepared) => prepared,
        Err(err) => {
            // 不能漏掉已经占用的槽位，否则存储故障会让 API 永久 429。
            state.admission.release_turn(run_id);
            return Err(err);
        }
    };

    tracing::info!(
        %thread_id,
        %run_id,
        user = %user_id,
        history_messages = history.len(),
        "接受回合"
    );
    let turn_id = TurnId::now();
    let turn = Turn {
        id: turn_id,
        thread_id,
        run_id,
        index: turn_index,
        status: TurnStatus::Running,
    };
    let user_item = Item {
        seq: None,
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        kind: ItemKind::UserMessage {
            text: prompt.clone(),
        },
    };
    if let Err(err) = persist_turn_start(state, thread_id, run_id, turn, user_item).await {
        // 存储失败时不接受这个回合：没落库的历史不可重放。
        state.admission.release_turn(run_id);
        return Err(err);
    }

    spawn_run(state, thread_id, run_id, turn_id, history, prompt, model);
    Ok(StartedTurn { run_id, turn_id })
}

/// 构造用户的 home 工作区（`ensure_home` 会按用户去重，幂等）。
fn home_workspace(state: &AppState, user_id: &str) -> roostbot_protocol::Workspace {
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

/// 读历史：读 items → 投影成模型消息，并算出本轮 turn.index。
async fn load_history(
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
/// 必须在返回 202 **之前**完成：否则紧接着的 GET 可能读到旧历史。
async fn persist_turn_start(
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

/// 目录错误 → 契约 §4 的 400 `model_unavailable`。
fn model_unavailable(key: &str, err: &CatalogError) -> ApiError {
    let message = match err {
        CatalogError::UnknownModel(_) => format!("未知模型 {key}"),
        CatalogError::Locked { tier, plan } => {
            format!("模型 {key} 需要套餐 tier {tier}，当前套餐 tier {plan}")
        }
        CatalogError::ProviderMissing(provider) => {
            format!("模型 {key} 的 provider {provider} 未配置")
        }
        CatalogError::KeyMissing(env) => format!("模型 {key} 的密钥（环境变量 {env}）未配置"),
        CatalogError::Invalid(reason) => format!("模型清单无效: {reason}"),
    };
    tracing::warn!(model = %key, reason = err.reason(), error = %err, "模型不可用");
    ApiError::ModelUnavailable {
        model: key.to_owned(),
        reason: err.reason(),
        message,
    }
}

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

/// 在后台跑一个回合。
///
/// turn 与用户消息已经由 [`persist_turn_start`] 写好；这里只负责：引擎产生的 item
/// 由单条 mpsc 串行写库，回合结束后写 `TurnFinished`，保证 `GET /threads/{id}`
/// 在回合结束时一定能读到完整历史。
fn spawn_run(
    state: &AppState,
    thread_id: ThreadId,
    run_id: RunId,
    turn_id: TurnId,
    history: Vec<Message>,
    prompt: String,
    model: Arc<dyn Model>,
) {
    state.runs.create(thread_id, run_id);
    let hub: RunHub = state.runs.clone();
    let admission = state.admission.clone();
    let store: Arc<dyn ThreadStore> = state.stores.thread.clone();
    // 审批接线（契约 approvals.md §5/§6）：每个 run 一个 broker，
    // 它知道 thread/run/turn，等待时长由 `ROOSTBOT_APPROVAL_TIMEOUT_SECS` 决定
    // （默认 300s），guarded 工具集合由 `ROOSTBOT_GUARDED_TOOLS` 决定。
    let approvals: Arc<dyn roostbot_store::ApprovalStore> = state.stores.approval.clone();
    let guarded_tools = approval_broker::guarded_tools_from_env();
    let approval_timeout = Duration::from_secs(approval_broker::approval_timeout_secs());

    tokio::spawn(async move {
        let scope = AgentScope::root(thread_id, run_id);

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
        let engine = Engine::new(model, Arc::new(ToolRegistry::new()), middlewares, 4);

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

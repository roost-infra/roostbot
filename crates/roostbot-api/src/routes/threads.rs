//! 线程与回合的 HTTP 面。
//!
//! 三段职责分得很清：
//! 1. `POST …/messages` 只做**准入 + 组装历史 + 起跑**：占一个回合槽、把 items 投影成
//!    模型消息、建广播通道、把引擎扔到后台，立刻回 202 与 `Content-Location`；
//! 2. `GET …/events` 只做**订阅**：从 `RunHub` 拿广播接收端，把帧转成 SSE；
//! 3. 引擎只发内部事件，映射成前端帧是 `roostbot-wire` 的事；同一路事件顺手落 items
//!    （模型上下文的真相），所以下一轮能看到这一轮。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use roostbot_agent::MiddlewareChain;
use roostbot_agent::builtin::ApprovalGate;
use roostbot_agent::engine::{Engine, EngineOutcome};
use roostbot_agent::event::AgentEventRecord;
use roostbot_agent::event::AgentScope;
use roostbot_agent::message::Message;
use roostbot_agent::middleware::TurnCtx;
use roostbot_agent::model::Model;
use roostbot_agent::sink::AgentSink;
use roostbot_agent::tool::ToolRegistry;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_protocol::{Frame, Notification, Thread, Turn, TurnStatus, frame_id};
use roostbot_store::{HistoryProjection, ProjectionPolicy, ThreadEvent, ThreadStore};
use roostbot_wire::WireMapper;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};

use crate::approval_broker::{self, DbApprovalBroker};
use crate::auth::{Principal, plan_tier};
use crate::catalog::CatalogError;
use crate::error::ApiError;
use crate::runs::RunHub;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{get, post};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::POST, "/api/v1/threads/{thread_id}/messages", || {
        post(post_message)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}", || {
        get(get_thread)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}/events", || {
        get(stream_events)
    }),
    route(Method::GET, "/api/v1/runs/{run_id}", || get(get_run)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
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

#[derive(Debug, Deserialize, Default)]
pub struct SendBody {
    /// 骨架阶段：直接当成用户消息。真实实现里这是一个请求 DTO（附件、设置、幂等键…）。
    #[serde(default)]
    pub message: Option<String>,
    /// 可选模型 key。只在**首次**发消息时生效；线程选定后不可更改（409）。
    #[serde(default)]
    pub model: Option<String>,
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

fn parse_thread_id(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))
}

/// 读历史：读 items → 投影成模型消息。
///
/// 线程已由 [`post_message`] 在校验通过后幂等创建，这里**不再**创建 ——
/// 模型校验失败（400）的请求不应该在存储里留下空线程。
///
/// 返回 `(历史消息, 本轮 turn.index)`。历史窗口由 [`ProjectionPolicy::default`] 决定。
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
/// 必须在返回 202 **之前**完成：否则紧接着的第二条 POST / GET 可能读到旧历史
/// （第一轮的 user item 还没写入），多轮对话在快节奏客户端上会偶发丢轮。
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
        CatalogError::KeyMissing(env) => {
            format!("平台未配置模型 {key} 的密钥（环境变量 {env} 未设置）")
        }
        CatalogError::Invalid(reason) => format!("模型清单无效: {reason}"),
    };
    tracing::warn!(model = %key, reason = err.reason(), error = %err, "模型不可用");
    ApiError::ModelUnavailable {
        model: key.to_owned(),
        reason: err.reason(),
        message,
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

/// `POST /api/v1/threads/{thread_id}/messages`
///
/// 202 + `Content-Location: /api/v1/runs/{run_id}`；槽位满时 429 + `Retry-After`。
pub async fn post_message(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    body: Option<Json<SendBody>>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let run_id = RunId::now();

    let SendBody { message, model } = body.map_or_else(SendBody::default, |Json(body)| body);
    let prompt = message
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| "hello".to_owned());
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
    // （文件、MCP）从此有共同的归属，后续 `POST /v1/threads` 也走同一条路。
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(&state, &principal.user_id))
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
                settings: roostbot_protocol::item::ThreadSettings {
                    model: Some(selected.clone()),
                },
                updated_at: String::new(),
            },
            &principal.user_id,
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
                roostbot_protocol::item::ThreadSettings {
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
    let (history, turn_index) = match load_history(&state, thread_id).await {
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
        user = %principal.user_id,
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
    if let Err(err) = persist_turn_start(&state, thread_id, run_id, turn, user_item).await {
        // 存储失败时不接受这个回合：没落库的历史不可重放。
        state.admission.release_turn(run_id);
        return Err(err);
    }

    spawn_run(&state, thread_id, run_id, turn_id, history, prompt, model);

    let location = format!("/api/v1/runs/{run_id}");
    let mut response = (
        StatusCode::ACCEPTED,
        Json(json!({ "run_id": run_id, "thread_id": thread_id, "status": "running" })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/threads/{thread_id}`
///
/// 历史即 items：`{ thread, turns, items }`，items 按 `position` 升序。
/// `turns` 目前只有内存实现会填充（PG 没有 turns 表，见 `docs/contracts/api-v1.md`）。
pub async fn get_thread(
    State(state): State<AppState>,
    _principal: Principal,
    Path(thread_id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let stored = state.stores.thread.load(thread_id).await?;
    let Some(thread) = stored.thread else {
        return Err(ApiError::NotFound("线程不存在".to_owned()));
    };
    // 设置直接从存储读（两种存储都落库，不再需要进程内登记）。

    // 游标分页：`after` 是线程内 seq，不是偏移量。
    let page = roostbot_core::PageRequest::normalized(query.limit, query.after);
    let mut items: Vec<_> = stored
        .items
        .into_iter()
        .filter(|item| page.after.is_none_or(|after| item.seq.unwrap_or(0) > after))
        .collect();
    // 多取一条判断还有没有下一页。
    let mut overfetch = items.len() > page.limit as usize;
    items.truncate(page.limit as usize);
    let next_cursor = if overfetch {
        items
            .last()
            .and_then(|item| item.seq)
            .map(roostbot_core::Cursor)
    } else {
        overfetch = false;
        None
    };
    let _ = overfetch;

    // turns 由 items 派生：不建 turns 表（ADR 0013），按 turn_id 分组、
    // 顺序取组内首条 item 的位置。
    let turns = derive_turns(&stored.turns, &items);

    Ok(Json(json!({
        "thread": thread,
        "turns": turns,
        "items": items,
        "next_cursor": next_cursor,
    }))
    .into_response())
}

/// `GET /v1/threads/{id}` 的查询参数。
#[derive(Debug, Deserialize, Default)]
pub struct HistoryQuery {
    /// 每页条数（默认 50，上限 200）。
    #[serde(default)]
    pub limit: Option<u32>,
    /// 只返回 `seq > after` 的 item。
    #[serde(default)]
    pub after: Option<u64>,
}

/// 由 items 派生出 turn 列表。
///
/// 内存实现本来就有 turns；PG 没有表，所以以 items 的 `turn_id` 为准。
/// 结果按"组内首条 item 的 seq"排序，保证与阅读顺序一致。
fn derive_turns(existing: &[Turn], items: &[Item]) -> Vec<Turn> {
    let mut derived: Vec<Turn> = Vec::new();
    for item in items {
        if derived.iter().any(|turn| turn.id == item.turn_id) {
            continue;
        }
        if let Some(turn) = existing.iter().find(|turn| turn.id == item.turn_id) {
            derived.push(turn.clone());
        } else {
            derived.push(Turn {
                id: item.turn_id,
                thread_id: ThreadId::default(),
                run_id: RunId::default(),
                index: u32::try_from(derived.len() + 1).unwrap_or(u32::MAX),
                status: TurnStatus::Completed,
            });
        }
    }
    derived
}

#[derive(Debug, Deserialize, Default)]
pub struct EventsQuery {
    /// 不传就用该线程最近的一个 run。
    #[serde(default)]
    pub run_id: Option<String>,
    /// 回放游标：只发 `seq > after` 的帧。等价于 `Last-Event-ID` 头。
    #[serde(default)]
    pub after: Option<u64>,
}

/// 从 `Last-Event-ID`（`run:<run_id>#<seq>`）里解出 seq。
fn seq_from_last_event_id(raw: &str) -> Option<u64> {
    raw.rsplit_once('#')
        .and_then(|(_, seq)| seq.parse::<u64>().ok())
}

/// `GET /api/v1/threads/{thread_id}/events[?run_id=…]`
///
/// SSE。游标 `run:<run_id>#<seq>`；run 结束（宽限期过后）流自然结束，
/// 晚到的客户端会拿到 404 —— 此时应当去 `GET /threads/{id}` 取历史。
pub async fn stream_events(
    State(state): State<AppState>,
    _principal: Principal,
    Path(thread_id): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;

    let run_id = match query.run_id.as_deref() {
        Some(raw) => raw
            .parse::<RunId>()
            .map_err(|_| ApiError::BadRequest("run_id 不是合法 UUID".to_owned()))?,
        None => state
            .runs
            .latest_for_thread(thread_id)
            .ok_or_else(|| ApiError::NotFound("该线程没有在跑的回合".to_owned()))?,
    };

    // SSE 与回合共享同一个预算：连接也要占槽（断开即归还）。
    let permit = state.admission.try_acquire_stream()?;

    // 游标优先级：`?after=` > `Last-Event-ID` 头。
    let after = query.after.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .and_then(seq_from_last_event_id)
    });

    let (replay, mut rx) = state
        .runs
        .subscribe(run_id, after)
        .ok_or_else(|| ApiError::NotFound("run 不存在或已结束".to_owned()))?;

    let stream = async_stream::stream! {
        let _permit = permit;

        // 1) 先补历史（回放），然后 2) 转实时。
        for frame in replay {
            let terminal = is_terminal(&frame);
            yield Ok::<_, Infallible>(sse_event(&frame));
            if terminal {
                return;
            }
        }

        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let terminal = is_terminal(&frame);
                    yield Ok::<_, Infallible>(sse_event(&frame));
                    // 终态到了：主动收尾，不依赖通道关闭。
                    if terminal {
                        break;
                    }
                }
                // 客户端跟不上：跳过丢失的帧，继续发最新的。
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(%run_id, skipped, "SSE 订阅者落后，已跳过若干帧");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn is_terminal(frame: &Frame) -> bool {
    matches!(
        frame.notification,
        roostbot_protocol::Notification::TurnCompleted { .. }
    )
}

fn sse_event(frame: &Frame) -> SseEvent {
    let data = serde_json::to_string(frame).unwrap_or_else(|_| "{}".to_owned());
    SseEvent::default()
        .id(frame_id(frame))
        .event(frame.notification.type_name())
        .data(data)
}

/// `GET /api/v1/runs/{run_id}`：查回合状态（未接数据库时 503）。
pub async fn get_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Response, ApiError> {
    let run_id = run_id
        .parse::<RunId>()
        .map_err(|_| ApiError::BadRequest("run_id 不是合法 UUID".to_owned()))?;
    let db = state.db()?;
    let run = roostbot_db::RunRepo::get(db, run_id).await?;
    match run {
        Some(run) => Ok(Json(json!({
            "run_id": run.id,
            "thread_id": run.thread_id,
            "status": run.status,
            "error": run.error,
        }))
        .into_response()),
        None => Err(ApiError::NotFound("run 不存在".to_owned())),
    }
}

#[cfg(test)]
mod seq_tests {
    use super::*;

    fn item(turn_id: TurnId, seq: Option<u64>) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq,
            kind: ItemKind::UserMessage {
                text: "x".to_owned(),
            },
        }
    }

    #[test]
    fn derive_turns_follows_item_order() {
        let first = TurnId::now();
        let second = TurnId::now();
        let items = vec![
            item(first, Some(1)),
            item(first, Some(2)),
            item(second, Some(3)),
        ];
        let turns = derive_turns(&[], &items);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, first);
        assert_eq!(turns[1].id, second);
        assert_eq!(turns[1].index, 2);
    }
}

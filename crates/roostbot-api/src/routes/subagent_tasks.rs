//! 子代理任务面板（子代理详情页的四条接口）。
//!
//! 路由都在 `/api/v1/threads/{thread_id}/tasks/{task_id}/…` 下，`task_id` 是
//! **前端手里的任务 id**：可能是登记表里的短名字（`sa-xxxxxxxx`），也可能是
//! `sub_agent_result` 事件里带出来的子线程 id。两种都要认（见 [`resolve_task`]）。
//!
//! 数据来源分三层，各司其职：
//!
//! - **子代理登记表**（`subagents`，迁移 0026）：归属、父子关系、登记终态；
//! - **线程存储**（`threads` / `items`）：子线程元数据与 transcript（唯一真相）；
//! - **run 账本**（`runs`）：本次 run 的 status / error / started_at / finished_at。
//!   没有账本行时 `status` / `error` 是 `null`，**不拿登记表的旧值编一个答案**。
//!
//! ## 为什么 messages 走 thread inbox 而不是 `SubAgentHub`
//!
//! `SubAgentHub` 是**每回合一个**：`conversation.rs` 在起跑时创建它、交给工具面，
//! 回合结束就随工具注册表一起丢掉；`AppState` 里没有、也不该有它（那是运行层
//! 而不是 HTTP 层的状态）。HTTP 手里唯一能跨回合、跨副本触达子代理的通道就是
//! `thread_inbox`：引擎每一步组装请求前都会 `claim_steering(run_id)`，所以把一条
//! `steer` 写进子线程的收件箱，语义上就是"投递给正在跑的那个子代理"。
//!
//! 这也正是题目要求的降级：子代理的回合不在本进程（多实例/另一个副本）时，
//! 进程内的 hub 本来也够不着，inbox 是**唯一**能工作的路径；单实例下它与
//! hub 的 `send` 走同一套引擎侧消费逻辑。因此这里统一写 inbox，不做"先试 hub、
//! 失败再降级"的假分支——那只会让两条路径的行为漂移。
//! 子代理已经结束（登记终态或没有在跑的 run）→ `409 subagent_finished`。
//!
//! ## cancel 是协作式取消
//!
//! `POST …/cancel` 只调 [`Cancels::cancel_run`]（与主回合的 interrupt 同一面
//! flag），由引擎在检查点自己退出并写终态；接口回的是"有没有请求到取消"，
//! 不是"已经停了"。已结束 → **200 幂等**（`cancelled:false` + 原因），不是 404。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::Method;
use axum::routing::{get, post};
use roostbot_core::{ItemId, RunId, ThreadId};
use roostbot_protocol::TurnStatus;
use roostbot_protocol::item::Thread;
use roostbot_store::{InboxKind, NewInboxItem, SubAgentRecord, TurnRun};
use roostbot_wire::history::replay_events;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(
        Method::GET,
        "/api/v1/threads/{thread_id}/tasks/{task_id}/status",
        || get(task_status),
    ),
    route(
        Method::GET,
        "/api/v1/threads/{thread_id}/tasks/{task_id}/history",
        || get(task_history),
    ),
    route(
        Method::POST,
        "/api/v1/threads/{thread_id}/tasks/{task_id}/messages",
        || post(post_task_message),
    ),
    route(
        Method::POST,
        "/api/v1/threads/{thread_id}/tasks/{task_id}/cancel",
        || post(cancel_task),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 一次 history 最多回多少条 item。超出取**最新的**那些（详情页要的是最近进展），
/// 并在响应与每条 `data` 上标 `truncated`。
const HISTORY_LIMIT: usize = 500;

/// `input_id` 的长度上限（与 `Idempotency-Key` 同一量级，防止一个键把唯一索引撑爆）。
const MAX_INPUT_ID_LEN: usize = 200;

/// 解析 `{thread_id}`。非法 UUID → 400（与其它线程路由同一套码）。
fn parse_thread_id(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>().map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_thread_id",
            "thread_id": raw,
            "message": "thread_id 不是合法 UUID",
        }))
    })
}

/// `task_id` 既不是 `sa-…` 也不是 UUID → 400。
///
/// 注意与"格式合法但不存在"的区别：后者是 404，不泄露存在性。
fn invalid_task_id(raw: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_task_id",
        "task_id": raw,
        "message": "task_id 既不是子代理名（sa-xxxxxxxx）也不是线程 id",
    }))
}

fn task_not_found() -> ApiError {
    ApiError::not_found_with(json!({
        "code": "task_not_found",
        "message": "这个线程下没有该子代理任务",
    }))
}

/// `sa-` + 8 位十六进制（`SubAgentHub::next_id` 的形状）。
fn is_name_shape(raw: &str) -> bool {
    let Some(hex) = raw.strip_prefix("sa-") else {
        return false;
    };
    hex.len() == 8 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 解析并校验归属。
///
/// **优先级：先按登记表的 `name` 查，再按子线程 id 查。** 依据是前端两个来源：
/// 任务面板的 id 是 `sa-…` 短名字；而 `sub_agent_result` 事件 / 旧数据里出现的是
/// 子线程 id。名字优先保证同一个 `task_id` 在两套 id 空间里不歧义（UUID 不可能
/// 长成 `sa-…`，所以实际上两种形状也互斥）。
///
/// 归属校验：`subagents.user_id` 必须是当前用户、`parent_thread_id` 必须是路径里的
/// 线程，否则一律 404——不区分"别人的"与"不存在"，避免泄露存在性。
async fn resolve_task(
    state: &AppState,
    principal: &Principal,
    parent_thread_id: ThreadId,
    task_id: &str,
) -> Result<SubAgentRecord, ApiError> {
    let as_thread = task_id.parse::<ThreadId>().ok();
    if !is_name_shape(task_id) && as_thread.is_none() {
        return Err(invalid_task_id(task_id));
    }

    // 名字优先：即使用户给的是 UUID 形状，也先当名字查一次（`get` 是主键查询）。
    let mut record = state.stores.subagent.get(task_id).await?;
    if record.is_none()
        && let Some(thread_id) = as_thread
    {
        record = state.stores.subagent.by_thread(thread_id).await?;
    }
    let Some(record) = record else {
        return Err(task_not_found());
    };
    if record.user_id != principal.user_id || record.parent_thread_id != parent_thread_id {
        return Err(task_not_found());
    }
    Ok(record)
}

/// 子线程元数据（不拉 items）：status / messages / cancel 只需要它。
async fn child_thread(state: &AppState, record: &SubAgentRecord) -> Result<Thread, ApiError> {
    let thread = match state.stores.thread.load_thread(record.thread_id).await {
        Ok(Some(thread)) => thread,
        Ok(None) => return Err(task_not_found()),
        Err(err) => return Err(err.into()),
    };
    // 登记表与线程列必须一致；不一致时按"不存在"处理，不拿半条链的数据回答。
    if thread.parent_thread_id != Some(record.parent_thread_id) {
        return Err(task_not_found());
    }
    Ok(thread)
}

/// run 账本的一条投影。`status = None` 表示"没有账本行"，与 `running` 不同。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunFacts {
    run_id: RunId,
    status: Option<&'static str>,
    error: Option<String>,
    started_ms: Option<i64>,
    finished_ms: Option<i64>,
}

impl RunFacts {
    /// 账本里没有这条 run：status/error/timing 全是 null，但保留登记表里的 run_id
    /// 供前端归档（frontend `putTaskRun` 对没有事实的 run 是 no-op）。
    fn missing(run_id: RunId) -> Self {
        Self {
            run_id,
            status: None,
            error: None,
            started_ms: None,
            finished_ms: None,
        }
    }

    /// 内存实现只有 turn 的状态，没有 error / 时间戳（那是 `runs` 账本列）。
    fn from_turn(turn_run: TurnRun) -> Self {
        Self {
            run_id: turn_run.run_id,
            status: Some(turn_status_text(turn_run.status)),
            error: None,
            started_ms: None,
            finished_ms: None,
        }
    }

    fn from_run(run: &roostbot_db::Run) -> Self {
        Self {
            run_id: RunId::from_uuid(run.id),
            status: Some(run_status_text(&run.status)),
            error: run.error.clone(),
            started_ms: Some(run.started_at.timestamp_millis()),
            finished_ms: run.finished_at.map(|at| at.timestamp_millis()),
        }
    }
}

/// `TurnStatus` → 前端显示词汇。`Interrupted` 按失败归类（与
/// `SubAgentStatus::from_turn` 一致）：它没有给出结论，不能当成功摘要。
fn turn_status_text(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => "running",
        TurnStatus::Completed => "completed",
        TurnStatus::Failed | TurnStatus::Interrupted => "failed",
        TurnStatus::Cancelled => "cancelled",
    }
}

/// `runs.status` → 前端显示词汇。未知取值按 `failed`（读路径不把坏数据当成功）。
fn run_status_text(raw: &str) -> &'static str {
    match roostbot_db::RunStatusDb::parse(raw) {
        roostbot_db::RunStatusDb::Queued | roostbot_db::RunStatusDb::Running => "running",
        roostbot_db::RunStatusDb::Completed => "completed",
        roostbot_db::RunStatusDb::Failed | roostbot_db::RunStatusDb::Interrupted => "failed",
        roostbot_db::RunStatusDb::Cancelled => "cancelled",
    }
}

/// 取该子代理**最新 run** 的账本事实。
///
/// 先用 `(子线程, 登记 turn)` 反查 run：turn 不在 → 没有账本行。有数据库时再读
/// `runs` 行拿 error / 时间戳；没有数据库（内存模式）只能从 turn 拿状态。
async fn run_facts(state: &AppState, record: &SubAgentRecord) -> Result<RunFacts, ApiError> {
    let Some(turn_run) = state
        .stores
        .thread
        .run_for_turn(record.thread_id, record.turn_id)
        .await?
    else {
        return Ok(RunFacts::missing(record.run_id));
    };
    let Some(db) = state.db.as_ref() else {
        return Ok(RunFacts::from_turn(turn_run));
    };
    match roostbot_db::RunRepo::get(db, turn_run.run_id).await? {
        // run 行竟然指向别的线程：按缺失处理，不把别人的 run 答案借过来。
        Some(run) if run.thread_id == record.thread_id.as_uuid() => Ok(RunFacts::from_run(&run)),
        _ => Ok(RunFacts::missing(turn_run.run_id)),
    }
}

/// RFC 3339 → epoch 毫秒。解析不了就是 `null`（读路径不 panic）。
fn epoch_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// run 的模型只有"与发起者不同"时才是新闻。
///
/// 我们没有 `runs.model` 列：子代理回合的模型选择落在子线程的 `settings.model`
/// （`start_turn` 的选择规则：bot > 线程设置 > 请求 > 目录默认）。因此这里比较
/// 子线程与父线程的线程级模型；相同 / 任一方未知 → 字段整个不出现。
fn run_model(state: &AppState, child: &Thread, parent: Option<&Thread>) -> Option<Value> {
    let model = child.settings.model.as_deref()?;
    let launcher = parent.and_then(|thread| thread.settings.model.as_deref());
    if launcher == Some(model) {
        return None;
    }
    let provider = state
        .catalog
        .list_for_tier(u32::MAX)
        .into_iter()
        .find(|view| view.key.as_str() == model)?
        .provider;
    Some(json!({ "id": model, "provider": provider }))
}

/// `GET …/status` 的响应体（独立成函数是为了不接数据库也能测账本字段的映射）。
fn status_body(
    task_id: &str,
    facts: &RunFacts,
    last_activity_ms: Option<i64>,
    model: Option<Value>,
) -> Value {
    let mut body = json!({
        "task_id": task_id,
        "status": facts.status,
        "error": facts.error,
        "last_activity_ms": last_activity_ms,
        "run_id": facts.run_id.to_string(),
        "started_ms": facts.started_ms,
        "finished_ms": facts.finished_ms,
    });
    if let Some(model) = model
        && let Some(object) = body.as_object_mut()
    {
        object.insert("model".to_owned(), model);
    }
    body
}

/// `GET /api/v1/threads/{thread_id}/tasks/{task_id}/status`
///
/// 前端用它补一张"本会话没看过终态"的卡片：`status` 为 `null` 时表示账本里没有
/// 这条 run，卡片保持原样，不是失败也不是成功。
pub async fn task_status(
    State(state): State<AppState>,
    principal: Principal,
    Path((thread_raw, task_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&thread_raw)?;
    let record = resolve_task(&state, &principal, thread_id, &task_id).await?;
    let child = child_thread(&state, &record).await?;
    let parent = state
        .stores
        .thread
        .load_thread(record.parent_thread_id)
        .await?;
    let facts = run_facts(&state, &record).await?;
    let body = status_body(
        &task_id,
        &facts,
        epoch_ms(&child.updated_at),
        run_model(&state, &child, parent.as_ref()),
    );
    Ok(Json(body))
}

/// `GET /api/v1/threads/{thread_id}/tasks/{task_id}/history`
///
/// 子线程的 items → 前端 replay 认识的 `{event, data}`（映射在
/// [`roostbot_wire::history`]，与主聊天回放同一套词汇）。只读。
pub async fn task_history(
    State(state): State<AppState>,
    principal: Principal,
    Path((thread_raw, task_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&thread_raw)?;
    let record = resolve_task(&state, &principal, thread_id, &task_id).await?;
    let stored = match state.stores.thread.load(record.thread_id).await {
        Ok(stored) => stored,
        Err(roostbot_store::StoreError::NotFound(_)) => return Err(task_not_found()),
        Err(err) => return Err(err.into()),
    };
    if stored
        .thread
        .as_ref()
        .is_none_or(|thread| thread.parent_thread_id != Some(record.parent_thread_id))
    {
        return Err(task_not_found());
    }

    // 先按 seq 排好再截断：两种存储本来都按升序返回，但分页/未来实现不该让
    // "取最新 500 条"变成"取数组最后 500 个"。
    let mut ordered = stored.items;
    ordered.sort_by_key(|item| item.seq.unwrap_or(u64::MAX));
    let total = ordered.len();
    let truncated = total > HISTORY_LIMIT;
    // 超出上限取最新的 500 条：详情页要看的是最近进展，而不是最早的开场白。
    // （整体仍按 seq 升序，回放顺序不变。）
    let start = total.saturating_sub(HISTORY_LIMIT);
    let items: Vec<Value> = replay_events(&ordered[start..])
        .into_iter()
        .map(|event| {
            let mut data = event.data;
            if truncated && let Some(object) = data.as_object_mut() {
                object.insert("truncated".to_owned(), Value::Bool(true));
            }
            json!({ "event": event.event, "data": data })
        })
        .collect();
    Ok(Json(json!({
        "task_id": task_id,
        "items": items,
        "truncated": truncated,
        "total": total,
    })))
}

#[derive(Debug, Deserialize)]
pub struct MessageBody {
    pub content: String,
    pub input_id: String,
}

/// `POST /api/v1/threads/{thread_id}/tasks/{task_id}/messages`
///
/// 把用户输入投递给**正在跑**的子代理：写一条绑定当前 run 的 `thread_inbox`
/// `steer`。引擎下一步组装请求前 `claim_steering` 取走它，落成 `user_message`
/// item，并回 `inbox_spliced` 帧——与主线程 steer 完全同一条路径。
pub async fn post_task_message(
    State(state): State<AppState>,
    principal: Principal,
    Path((thread_raw, task_id)): Path<(String, String)>,
    body: Option<Json<MessageBody>>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&thread_raw)?;
    let Some(Json(body)) = body else {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_message_body",
            "message": "请求体必须是 {content, input_id} 的 JSON 对象",
        })));
    };
    if body.content.trim().is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "empty_message",
            "message": "content 不能为空",
        })));
    }
    if body.input_id.trim().is_empty() || body.input_id.len() > MAX_INPUT_ID_LEN {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_input_id",
            "message": format!("input_id 不能为空且不能超过 {MAX_INPUT_ID_LEN} 字节"),
        })));
    }

    let record = resolve_task(&state, &principal, thread_id, &task_id).await?;
    // 加载线程只做存在性校验；真正的"是否还在跑"以 run 为准（登记终态先挡一层，
    // 避免 run 刚结束、终态还没写回时的窗口里把消息投给一个已死的 run）。
    let _child = child_thread(&state, &record).await?;
    if record.status.is_terminal() {
        return Err(subagent_finished(&record));
    }
    let Some(run_id) = state.stores.thread.running_run(record.thread_id).await? else {
        return Err(subagent_finished(&record));
    };

    let queued = state
        .stores
        .inbox
        .append(NewInboxItem {
            // 收件箱 id 就是它最终落成 item 时的 id，前端可以按 id 去重。
            id: ItemId::now(),
            thread_id: record.thread_id,
            user_id: &principal.user_id,
            run_id: Some(run_id),
            kind: InboxKind::Steer,
            content: &body.content,
            attachments: &[],
            // `input_id` 是调用方给这条消息的名字，也让重发幂等。
            idempotency_key: Some(body.input_id.as_str()),
        })
        .await?;

    // 如实报告队列位置：还 pending 就是第几条；引擎已经取走（或没有队列）就是 null。
    let pending = state.stores.inbox.list_pending(record.thread_id).await?;
    let queue_position = pending
        .iter()
        .position(|row| row.id == queued.id)
        .and_then(|index| u32::try_from(index + 1).ok());

    Ok(Json(json!({
        "success": true,
        "tool_call_id": Value::Null,
        "display_id": format!("Task-{}", record.name),
        "queue_position": queue_position,
        "input_id": body.input_id,
    })))
}

/// 409 `subagent_finished`：子代理已经结束，消息不再投递。
fn subagent_finished(record: &SubAgentRecord) -> ApiError {
    ApiError::conflict_with(json!({
        "code": "subagent_finished",
        "task_id": record.name,
        "status": record.status.as_str(),
        "message": "子代理已结束，不能再收消息",
    }))
}

/// `POST /api/v1/threads/{thread_id}/tasks/{task_id}/cancel`
///
/// 只请求取消（协作式）：回 `cancelled:true` 表示取消标记确实打到了本进程里
/// 在飞的那面 flag，不表示引擎已经停下。已结束时 **200 幂等**，让前端的
/// `CancelOutcome` 拿到一个明确原因，而不是拿 404 当"已经结束"。
pub async fn cancel_task(
    State(state): State<AppState>,
    principal: Principal,
    Path((thread_raw, task_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&thread_raw)?;
    let record = resolve_task(&state, &principal, thread_id, &task_id).await?;
    let _child = child_thread(&state, &record).await?;

    if record.status.is_terminal() {
        return Ok(Json(cancel_body(
            &task_id,
            thread_id,
            false,
            Some("already_finished"),
            &format!("子代理已结束（{}）", record.status.as_str()),
        )));
    }
    let Some(run_id) = state.stores.thread.running_run(record.thread_id).await? else {
        // 登记表还说 running、账本却没有在跑的 run：终态正在写回，等同"已结束"。
        return Ok(Json(cancel_body(
            &task_id,
            thread_id,
            false,
            Some("no_active_run"),
            "子代理没有在跑的回合",
        )));
    };
    if state.cancels.cancel_run(run_id) {
        return Ok(Json(cancel_body(
            &task_id,
            thread_id,
            true,
            None,
            &format!("cancelling {run_id}"),
        )));
    }
    // 在跑但 flag 不在本进程（另一个副本执行这个 run）：不撒谎说已取消。
    Ok(Json(cancel_body(
        &task_id,
        thread_id,
        false,
        Some("another_run_active"),
        &format!("子代理的回合不在本进程（run {run_id}），无法在这里设置取消标记"),
    )))
}

/// 前端 `CancelOutcome` 的形状（`apps/web/src/pages/ChatAgent/utils/cancelOutcome.ts`）。
fn cancel_body(
    task_id: &str,
    thread_id: ThreadId,
    cancelled: bool,
    state: Option<&str>,
    message: &str,
) -> Value {
    let mut body = json!({
        "cancelled": cancelled,
        "thread_id": thread_id.to_string(),
        "task_id": task_id,
        "message": message,
        // 我们的取消不回收 steer（inbox 里没被取走的消息留给下一回合）；
        // 字段保留是为了与前端类型一致。
        "returned_steers": [],
    });
    if let Some(state) = state
        && let Some(object) = body.as_object_mut()
    {
        object.insert("state".to_owned(), Value::String(state.to_owned()));
    }
    body
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::Path;
    use axum::http::{Request, StatusCode};
    use roostbot_agent::SubAgentHub;
    use roostbot_agent::cancel::CancelFlag;
    use roostbot_core::{TurnId, WorkspaceId};
    use roostbot_protocol::item::{
        Item, ItemId, ItemKind, ItemStatus, Thread, ThreadSettings, Turn, TurnStatus,
    };
    use roostbot_store::{SubAgentStatus, ThreadEvent};
    use tower::ServiceExt;

    use roostbot_core::{Env, Settings};

    use crate::catalog::ModelCatalog;
    use crate::state::AppState;

    use super::*;

    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-subagent-tasks-{}", ItemId::now())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .build()
    }

    struct Fixture {
        state: AppState,
        principal: Principal,
        parent: ThreadId,
        child: ThreadId,
        record: SubAgentRecord,
        run: RunId,
        turn: TurnId,
    }

    async fn create_thread(
        state: &AppState,
        id: ThreadId,
        workspace: WorkspaceId,
        parent: Option<ThreadId>,
        owner: &str,
    ) {
        state
            .stores
            .thread
            .create(
                Thread {
                    id,
                    workspace_id: workspace,
                    title: None,
                    parent_thread_id: parent,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                owner,
            )
            .await
            .expect("建线程");
    }

    async fn fixture_for(owner: &str) -> Fixture {
        let state = state();
        let workspace = WorkspaceId::now();
        let parent = ThreadId::now();
        let child = ThreadId::now();
        create_thread(&state, parent, workspace, None, owner).await;
        create_thread(&state, child, workspace, Some(parent), owner).await;

        let run = RunId::now();
        let turn = TurnId::now();
        let name = SubAgentHub::next_id();
        let record = state
            .stores
            .subagent
            .register(
                roostbot_store::NewSubAgent {
                    name: &name,
                    thread_id: child,
                    parent_thread_id: parent,
                    user_id: owner,
                    parent_turn_id: TurnId::now(),
                    depth: 1,
                    role: None,
                    run_id: run,
                    turn_id: turn,
                },
                3,
            )
            .await
            .expect("登记子代理");
        state
            .stores
            .thread
            .append(
                child,
                ThreadEvent::TurnStarted(Turn {
                    id: turn,
                    thread_id: child,
                    run_id: run,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("回合");

        Fixture {
            state,
            principal: Principal {
                user_id: owner.to_owned(),
            },
            parent,
            child,
            record,
            run,
            turn,
        }
    }

    async fn fixture() -> Fixture {
        fixture_for(USER).await
    }

    async fn status(fixture: &Fixture, task_id: &str) -> Result<Value, ApiError> {
        task_status(
            State(fixture.state.clone()),
            fixture.principal.clone(),
            Path((fixture.parent.to_string(), task_id.to_owned())),
        )
        .await
        .map(|Json(body)| body)
    }

    async fn history(fixture: &Fixture, task_id: &str) -> Result<Value, ApiError> {
        task_history(
            State(fixture.state.clone()),
            fixture.principal.clone(),
            Path((fixture.parent.to_string(), task_id.to_owned())),
        )
        .await
        .map(|Json(body)| body)
    }

    async fn send(
        fixture: &Fixture,
        task_id: &str,
        content: &str,
        input_id: &str,
    ) -> Result<Value, ApiError> {
        post_task_message(
            State(fixture.state.clone()),
            fixture.principal.clone(),
            Path((fixture.parent.to_string(), task_id.to_owned())),
            Some(Json(MessageBody {
                content: content.to_owned(),
                input_id: input_id.to_owned(),
            })),
        )
        .await
        .map(|Json(body)| body)
    }

    async fn cancel(fixture: &Fixture, task_id: &str) -> Result<Value, ApiError> {
        cancel_task(
            State(fixture.state.clone()),
            fixture.principal.clone(),
            Path((fixture.parent.to_string(), task_id.to_owned())),
        )
        .await
        .map(|Json(body)| body)
    }

    fn item(turn: TurnId, kind: ItemKind) -> Item {
        Item {
            id: ItemId::now(),
            turn_id: turn,
            status: ItemStatus::Completed,
            seq: None,
            kind,
        }
    }

    // ------------------------------------------------------------- status

    #[tokio::test]
    async fn status_resolves_a_short_name() {
        let fixture = fixture().await;
        let body = status(&fixture, &fixture.record.name)
            .await
            .expect("status");
        assert_eq!(body["task_id"], fixture.record.name);
        assert_eq!(body["status"], "running");
        assert_eq!(body["error"], Value::Null);
        assert_eq!(body["run_id"], fixture.run.to_string());
        assert!(body["last_activity_ms"].is_i64(), "线程有活动时间");
        assert!(body["model"].is_null(), "模型与父线程相同/未知时不出现");
    }

    #[tokio::test]
    async fn status_resolves_a_child_thread_id() {
        let fixture = fixture().await;
        let body = status(&fixture, &fixture.child.to_string())
            .await
            .expect("status");
        assert_eq!(body["task_id"], fixture.child.to_string());
        assert_eq!(body["status"], "running");
    }

    #[tokio::test]
    async fn status_of_someone_elses_task_is_404() {
        let bob = fixture_for("user-bob").await;
        let alice = Principal {
            user_id: USER.to_owned(),
        };
        let error = task_status(
            State(bob.state.clone()),
            alice,
            Path((bob.parent.to_string(), bob.record.name.clone())),
        )
        .await
        .expect_err("不是 alice 的任务");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        assert_eq!(error.detail_json()["code"], "task_not_found");
    }

    #[tokio::test]
    async fn status_of_an_unknown_task_is_404() {
        let fixture = fixture().await;
        let error = status(&fixture, "sa-deadbeef")
            .await
            .expect_err("没有这个子代理");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn status_under_another_parent_is_404() {
        let fixture = fixture().await;
        let other_parent = ThreadId::now();
        create_thread(&fixture.state, other_parent, WorkspaceId::now(), None, USER).await;
        let error = task_status(
            State(fixture.state.clone()),
            fixture.principal.clone(),
            Path((other_parent.to_string(), fixture.record.name.clone())),
        )
        .await
        .expect_err("父子关系对不上");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn status_reports_completed() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .subagent
            .finish(
                &fixture.record.name,
                SubAgentStatus::Completed,
                Some("done"),
            )
            .await
            .expect("写终态");
        finish_turn(&fixture, TurnStatus::Completed).await;
        let body = status(&fixture, &fixture.record.name)
            .await
            .expect("status");
        assert_eq!(body["status"], "completed");
        assert_eq!(body["error"], Value::Null);
    }

    #[tokio::test]
    async fn status_reports_failed() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .subagent
            .finish(&fixture.record.name, SubAgentStatus::Failed, None)
            .await
            .expect("写终态");
        finish_turn(&fixture, TurnStatus::Failed).await;
        let body = status(&fixture, &fixture.record.name)
            .await
            .expect("status");
        assert_eq!(body["status"], "failed");
        // 内存实现没有 runs.error 列：error 是 null，而不是编出来的空串。
        assert_eq!(body["error"], Value::Null);
    }

    #[tokio::test]
    async fn status_without_a_ledger_run_is_null() {
        let fixture = fixture().await;
        // 另一条子线程：登记了，但它的 turn 从来没跑过（账本无行）。
        let child = ThreadId::now();
        create_thread(
            &fixture.state,
            child,
            WorkspaceId::now(),
            Some(fixture.parent),
            USER,
        )
        .await;
        let name = SubAgentHub::next_id();
        let run = RunId::now();
        fixture
            .state
            .stores
            .subagent
            .register(
                roostbot_store::NewSubAgent {
                    name: &name,
                    thread_id: child,
                    parent_thread_id: fixture.parent,
                    user_id: USER,
                    parent_turn_id: TurnId::now(),
                    depth: 1,
                    role: None,
                    run_id: run,
                    turn_id: TurnId::now(),
                },
                3,
            )
            .await
            .expect("登记");
        let body = status(&fixture, &name).await.expect("status 不应 panic");
        assert_eq!(body["status"], Value::Null);
        assert_eq!(body["error"], Value::Null);
        assert_eq!(body["started_ms"], Value::Null);
        assert_eq!(body["finished_ms"], Value::Null);
        // 登记表里的 run id 仍然回给前端，便于归档。
        assert_eq!(body["run_id"], run.to_string());
    }

    /// 有数据库时 `runs.error` / 起止时间才存在；这段映射不依赖数据库就能测。
    #[test]
    fn status_body_carries_ledger_error_bounds_and_model() {
        let facts = RunFacts {
            run_id: RunId::now(),
            status: Some("failed"),
            error: Some("boom".to_owned()),
            started_ms: Some(1_000),
            finished_ms: Some(4_000),
        };
        let body = status_body(
            "sa-aaaaaaaa",
            &facts,
            Some(5_000),
            Some(json!({ "id": "echo", "provider": "local" })),
        );
        assert_eq!(body["status"], "failed");
        assert_eq!(body["error"], "boom");
        assert_eq!(body["started_ms"], 1_000);
        assert_eq!(body["finished_ms"], 4_000);
        assert_eq!(body["last_activity_ms"], 5_000);
        assert_eq!(body["model"]["id"], "echo");
        assert_eq!(body["model"]["provider"], "local");
    }

    // ------------------------------------------------------------ history

    #[tokio::test]
    async fn history_maps_items_in_reading_order() {
        let fixture = fixture().await;
        let items = vec![
            item(
                fixture.turn,
                ItemKind::UserMessage {
                    text: "查一下".into(),
                    images: Vec::new(),
                },
            ),
            item(
                fixture.turn,
                ItemKind::AgentMessage {
                    text: "在看".into(),
                },
            ),
            item(
                fixture.turn,
                ItemKind::Reasoning {
                    text: "先搜索".into(),
                },
            ),
            item(
                fixture.turn,
                ItemKind::ToolCall {
                    call_id: "c1".into(),
                    name: "search".into(),
                    args: json!({ "q": "x" }),
                },
            ),
            item(
                fixture.turn,
                ItemKind::ToolResult {
                    call_id: "c1".into(),
                    ok: true,
                    preview: "3 条".into(),
                    artifact: None,
                },
            ),
        ];
        fixture
            .state
            .stores
            .thread
            .append(
                fixture.child,
                ThreadEvent::ItemsUpserted {
                    run_id: fixture.run,
                    items,
                },
            )
            .await
            .expect("写 items");

        let body = history(&fixture, &fixture.record.name)
            .await
            .expect("history");
        let events = body["items"].as_array().expect("items");
        let names: Vec<&str> = events
            .iter()
            .map(|event| event["event"].as_str().expect("event"))
            .collect();
        assert_eq!(
            names,
            [
                "user_message",
                "message_chunk",
                "message_chunk",
                "message_chunk",
                "message_chunk",
                "tool_calls",
                "tool_call_result",
            ],
            "按 seq 升序：user → 正文 → reasoning(start/正文/complete) → 工具对"
        );
        assert_eq!(events[0]["data"]["content"], "查一下");
        assert_eq!(events[0]["data"]["role"], "user");
        assert_eq!(events[1]["data"]["content_type"], "text");
        assert_eq!(events[1]["data"]["content"], "在看");
        assert_eq!(events[5]["data"]["tool_calls"][0]["id"], "c1");
        assert_eq!(events[6]["data"]["tool_call_id"], "c1");
        assert_eq!(events[6]["data"]["status"], "success");
    }

    #[tokio::test]
    async fn history_caps_at_500_and_marks_truncated() {
        let fixture = fixture().await;
        let items: Vec<Item> = (1..=501)
            .map(|index| {
                item(
                    fixture.turn,
                    ItemKind::UserMessage {
                        text: format!("m{index}"),
                        images: Vec::new(),
                    },
                )
            })
            .collect();
        fixture
            .state
            .stores
            .thread
            .append(
                fixture.child,
                ThreadEvent::ItemsUpserted {
                    run_id: fixture.run,
                    items,
                },
            )
            .await
            .expect("写 items");

        let body = history(&fixture, &fixture.record.name)
            .await
            .expect("history");
        let events = body["items"].as_array().expect("items");
        assert_eq!(events.len(), HISTORY_LIMIT);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["total"], 501);
        // 截掉的是最早的，保留最新 500 条；每条 data 都带 truncated 标记。
        assert_eq!(events[0]["data"]["content"], "m2");
        assert_eq!(events[0]["data"]["truncated"], true);
        assert_eq!(events[499]["data"]["content"], "m501");
    }

    #[tokio::test]
    async fn history_of_someone_elses_task_is_404() {
        let bob = fixture_for("user-bob").await;
        let alice = Principal {
            user_id: USER.to_owned(),
        };
        let error = task_history(
            State(bob.state.clone()),
            alice,
            Path((bob.parent.to_string(), bob.record.name.clone())),
        )
        .await
        .expect_err("不是 alice 的任务");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    // ----------------------------------------------------------- messages

    #[tokio::test]
    async fn messages_deliver_a_steer_and_echo_the_input_id() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .thread
            .begin_run(fixture.child, fixture.run)
            .await
            .expect("在跑");

        let body = send(&fixture, &fixture.record.name, "再查一下", "input-1")
            .await
            .expect("投递");
        assert_eq!(body["success"], true);
        assert_eq!(body["input_id"], "input-1");
        assert_eq!(body["queue_position"], 1);
        assert_eq!(body["display_id"], format!("Task-{}", fixture.record.name));

        let pending = fixture
            .state
            .stores
            .inbox
            .list_pending(fixture.child)
            .await
            .expect("收件箱");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, InboxKind::Steer);
        assert_eq!(pending[0].run_id, Some(fixture.run), "绑定当前 run");
        assert_eq!(pending[0].content, "再查一下");
        assert_eq!(pending[0].idempotency_key.as_deref(), Some("input-1"));
        assert_eq!(pending[0].user_id, USER);

        // 同一个 input_id 重发是幂等的：不新增第二条 steer。
        send(&fixture, &fixture.record.name, "再查一下", "input-1")
            .await
            .expect("重发");
        assert_eq!(
            fixture
                .state
                .stores
                .inbox
                .list_pending(fixture.child)
                .await
                .expect("收件箱")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn messages_to_a_finished_task_are_409() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .subagent
            .finish(&fixture.record.name, SubAgentStatus::Completed, None)
            .await
            .expect("终态");
        finish_turn(&fixture, TurnStatus::Completed).await;
        let error = send(&fixture, &fixture.record.name, "还在吗", "input-1")
            .await
            .expect_err("已结束");
        assert_eq!(error.status(), StatusCode::CONFLICT);
        assert_eq!(error.detail_json()["code"], "subagent_finished");
    }

    #[tokio::test]
    async fn messages_to_an_unknown_task_are_404() {
        let fixture = fixture().await;
        let error = send(&fixture, "sa-deadbeef", "hi", "input-1")
            .await
            .expect_err("未知任务");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        assert_eq!(error.detail_json()["code"], "task_not_found");
    }

    // ------------------------------------------------------------- cancel

    #[tokio::test]
    async fn cancel_running_task_sets_the_flag() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .thread
            .begin_run(fixture.child, fixture.run)
            .await
            .expect("在跑");
        let flag: Arc<CancelFlag> =
            fixture
                .state
                .cancels
                .register(fixture.child, fixture.run, fixture.turn);

        let body = cancel(&fixture, &fixture.record.name).await.expect("取消");
        assert_eq!(body["cancelled"], true);
        assert_eq!(body["state"], Value::Null);
        assert_eq!(body["task_id"], fixture.record.name);
        assert!(flag.is_cancelled_flag(), "取消标记必须落到同一面 flag");
    }

    #[tokio::test]
    async fn cancel_finished_task_is_idempotent_200() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .subagent
            .finish(&fixture.record.name, SubAgentStatus::Completed, None)
            .await
            .expect("终态");
        finish_turn(&fixture, TurnStatus::Completed).await;
        let body = cancel(&fixture, &fixture.record.name).await.expect("取消");
        assert_eq!(body["cancelled"], false);
        assert_eq!(body["state"], "already_finished");
    }

    #[tokio::test]
    async fn cancel_of_a_run_on_another_instance_does_not_lie() {
        let fixture = fixture().await;
        fixture
            .state
            .stores
            .thread
            .begin_run(fixture.child, fixture.run)
            .await
            .expect("在跑");
        // 没有在本进程 register 取消标记：模拟另一个副本执行这个 run。
        let body = cancel(&fixture, &fixture.record.name).await.expect("取消");
        assert_eq!(body["cancelled"], false);
        assert_eq!(body["state"], "another_run_active");
    }

    // ----------------------------------------------------- 鉴权 / 非法参数

    #[tokio::test]
    async fn all_task_routes_require_a_bearer() {
        let fixture = fixture().await;
        let base = format!(
            "/api/v1/threads/{}/tasks/{}",
            fixture.parent, fixture.record.name
        );
        for (method, suffix) in [
            ("GET", "/status"),
            ("GET", "/history"),
            ("POST", "/messages"),
            ("POST", "/cancel"),
        ] {
            let response = crate::router::router(fixture.state.clone())
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(format!("{base}{suffix}"))
                        .body(Body::empty())
                        .expect("请求"),
                )
                .await
                .expect("路由");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {suffix} 必须要求 Bearer"
            );
        }
    }

    #[tokio::test]
    async fn invalid_task_id_is_400_with_a_code() {
        let fixture = fixture().await;
        let error = status(&fixture, "not-a-task").await.expect_err("非法格式");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.detail_json()["code"], "invalid_task_id");
    }

    #[tokio::test]
    async fn invalid_thread_id_is_400_with_a_code() {
        let fixture = fixture().await;
        let error = task_status(
            State(fixture.state.clone()),
            fixture.principal.clone(),
            Path(("nope".to_owned(), fixture.record.name.clone())),
        )
        .await
        .expect_err("非法线程 id");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.detail_json()["code"], "invalid_thread_id");
    }

    async fn finish_turn(fixture: &Fixture, status: TurnStatus) {
        fixture
            .state
            .stores
            .thread
            .append(
                fixture.child,
                ThreadEvent::TurnFinished {
                    run_id: fixture.run,
                    turn_id: fixture.turn,
                    status,
                    usage: None,
                },
            )
            .await
            .expect("回合终态");
    }
}

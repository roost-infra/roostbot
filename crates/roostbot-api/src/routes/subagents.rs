//! 引擎子代理（批次 9a 只读 + 批次 6c 写面）。
//!
//! 数据模型上子代理**就是另一个线程**（ADR 0006：`threads.parent_thread_id`
//! 一列就够）；批次 6c 补了一张**登记表**（迁移 0026），只为三件事：短名字
//! `sa-xxxxxxxx`、并发槽位、深度/终态。线程与历史仍在线程存储里。
//!
//! - `GET /api/v1/subagents`：列出 `parent_thread_id` 非空的线程（可按父线程过滤）；
//! - `GET /api/v1/subagents/{name}`：查一个子代理（`name` = 短名字或线程 id）；
//! - `GET /api/v1/subagents/{name}/turns`：该子代理的回合与 items；
//! - `PUT /api/v1/subagents/{name}`：取消（等价 `close` 工具）。幂等：
//!   已结束 → `200 {status: "finished"}`，在跑 → `200 {status: "cancelled"}`；
//! - `DELETE /api/v1/subagents/{name}`：从父线程移除——取消 + 断开关联 +
//!   删登记行，**不删子线程**（历史仍是事实），返回 `204`。
//!
//! 归属过滤在存储层（`ThreadStore::list_children` 带 `user_id`），
//! 不靠 handler 事后筛：跨用户列出/操作子代理等于泄露别人的对话。
//! 非本人 → 404（与只读面同一个 `subagent_not_found`，不区分"格式错"与"不存在"）。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, put};
use roostbot_core::ThreadId;
use roostbot_protocol::Thread;
use roostbot_store::{
    HistoryProjection, ProjectionPolicy, StoredThread, SubAgentRecord, SubAgentStatus,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/subagents", || get(list_subagents)),
    route(Method::GET, "/api/v1/subagents/{name}", || {
        get(get_subagent)
    }),
    route(Method::GET, "/api/v1/subagents/{name}/turns", || {
        get(list_turns)
    }),
    route(Method::PUT, "/api/v1/subagents/{name}", || {
        put(cancel_subagent)
    }),
    route(Method::DELETE, "/api/v1/subagents/{name}", || {
        delete(remove_subagent)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    /// 只看某个父线程派生的子代理。
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

fn normalize_limit(raw: Option<u32>) -> usize {
    raw.and_then(|value| usize::try_from(value).ok())
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT)
}

/// 子代理视图。`name` 是 v1 的稳定标识（= 线程 id），见模块文档。
fn subagent_view(thread: &Thread) -> Value {
    json!({
        "name": thread.id.to_string(),
        "thread_id": thread.id.to_string(),
        "parent_thread_id": thread.parent_thread_id.map(|parent| parent.to_string()),
        "title": thread.title,
        "model": thread.settings.model,
        "updated_at": thread.updated_at,
    })
}

/// 解析 `{name}`：短名字（`sa-…`，登记表里有）或线程 id（批次 9a 的旧形状）。
///
/// **非法名字也是 404**：不区分"格式错"与"不存在"。
async fn resolve_name(
    state: &AppState,
    name: &str,
) -> Result<(ThreadId, Option<SubAgentRecord>), ApiError> {
    if let Ok(thread_id) = name.parse::<ThreadId>() {
        let record = state.stores.subagent.by_thread(thread_id).await?;
        return Ok((thread_id, record));
    }
    match state.stores.subagent.get(name).await? {
        Some(record) => Ok((record.thread_id, Some(record))),
        None => Err(subagent_not_found()),
    }
}

/// 取一个**属于当前用户的子代理线程**。不是子代理 / 不是自己的都 404。
async fn owned_child(
    state: &AppState,
    principal: &Principal,
    name: &str,
) -> Result<(ThreadId, StoredThread, Option<SubAgentRecord>), ApiError> {
    let (thread_id, record) = resolve_name(state, name).await?;
    let threads = state.stores.thread.as_ref();
    let stored = match threads.load(thread_id).await {
        Ok(stored) => stored,
        Err(roostbot_store::StoreError::NotFound(_)) => return Err(subagent_not_found()),
        Err(err) => return Err(err.into()),
    };
    let Some(thread) = stored.thread.as_ref() else {
        return Err(subagent_not_found());
    };
    if thread.parent_thread_id.is_none() {
        return Err(subagent_not_found());
    }
    if threads.owner(thread_id).await?.as_deref() != Some(&principal.user_id) {
        return Err(subagent_not_found());
    }
    Ok((thread_id, stored, record))
}

fn subagent_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "subagent_not_found" }))
}

/// `GET /api/v1/subagents`
pub async fn list_subagents(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let parent = match query.parent_thread_id.as_deref() {
        Some(raw) => Some(
            raw.parse::<ThreadId>()
                .map_err(|_| ApiError::BadRequest("parent_thread_id 不是合法 UUID".to_owned()))?,
        ),
        None => None,
    };
    let children = state
        .stores
        .thread
        .list_children(&principal.user_id, parent, normalize_limit(query.limit))
        .await?;
    let subagents: Vec<Value> = children.iter().map(subagent_view).collect();
    Ok(Json(json!({
        "subagents": subagents,
        "next_cursor": Value::Null,
    })))
}

/// `GET /api/v1/subagents/{name}`
pub async fn get_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, stored, _) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    let model_messages = HistoryProjection::project(&stored.items, &ProjectionPolicy::default());
    Ok(Json(json!({
        "subagent": subagent_view(thread),
        "turns": turns_of(&stored).len(),
        "items": stored.items.len(),
        "context_messages": model_messages.len(),
    })))
}

/// `GET /api/v1/subagents/{name}/turns`
///
/// 回合与 items 都来自线程历史（items 是唯一真相），按 `turn_id` 分组、
/// 组内顺序即读取顺序；回合用 `index` 表达先后（从 1 开始）。
pub async fn list_turns(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, stored, _) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    Ok(Json(json!({
        "subagent": subagent_view(thread),
        "turns": turns_of(&stored),
    })))
}

/// `PUT /api/v1/subagents/{name}` —— 取消（等价 `close` 工具）。
///
/// 幂等：已经结束（登记终态或没有在跑的 run）→ `200 status: finished`；
/// 在跑且取消标记打到了 → `200 status: cancelled`。子代理的终态由引擎在
/// 检查点退出后写回（与 `POST …/interrupt` 的协作式取消同一套机制）。
pub async fn cancel_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, ApiError> {
    let (thread_id, _, record) = owned_child(&state, &principal, &name).await?;
    let body = |status: &str, run_id: Option<uuid::Uuid>| {
        json!({
            "name": name,
            "thread_id": thread_id.to_string(),
            "status": status,
            "run_id": run_id,
        })
    };

    if record
        .as_ref()
        .is_some_and(|record| record.status.is_terminal())
    {
        return Ok((StatusCode::OK, Json(body("finished", None))).into_response());
    }

    let Some(run_id) = state.stores.thread.running_run(thread_id).await? else {
        return Ok((StatusCode::OK, Json(body("finished", None))).into_response());
    };

    // 没有登记行（批次 9a 种下的子线程）时拿不到 turn；有登记行才可能取消。
    if let Some(record) = &record
        && state
            .cancels
            .cancel_for_turn(thread_id, record.turn_id)
            .is_some()
    {
        return Ok((
            StatusCode::OK,
            Json(body("cancelled", Some(run_id.as_uuid()))),
        )
            .into_response());
    }

    // 在跑但 flag 不在本进程（别的副本 / 刚结束）：不撒谎说已取消。
    Err(ApiError::conflict_with(json!({
        "code": "subagent_busy",
        "thread_id": thread_id.to_string(),
        "hint": "子代理的回合不在本进程，稍后重试或直接等它结束",
    })))
}

/// `DELETE /api/v1/subagents/{name}` —— 从父线程移除。
///
/// 三件事：取消（若在跑）、删登记行、把 `threads.parent_thread_id` 置空。
/// **不删子线程**：它的对话历史仍然是用户可读的事实（ADR 0013）。
pub async fn remove_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let (thread_id, _, record) = owned_child(&state, &principal, &name).await?;
    if let Some(record) = &record {
        if record.status == SubAgentStatus::Running {
            state.cancels.cancel_for_turn(thread_id, record.turn_id);
        }
        state
            .stores
            .subagent
            .finish(&record.name, SubAgentStatus::Cancelled, None)
            .await?;
        state.stores.subagent.remove(&record.name).await?;
    }
    state.stores.thread.detach_parent(thread_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// items → 回合视图。`turn_id` 只用于分组，**不**回显（它是内部 id 的形状之一；
/// 回合身份用 `index` 表达，与 `GET /threads/{id}` 的 turns 语义一致）。
fn turns_of(stored: &StoredThread) -> Vec<Value> {
    let mut turns: Vec<(uuid::Uuid, Vec<Value>)> = Vec::new();
    for item in &stored.items {
        let key = item.turn_id.as_uuid();
        let value = serde_json::to_value(item).unwrap_or(Value::Null);
        match turns.iter_mut().find(|(turn_id, _)| *turn_id == key) {
            Some((_, grouped)) => grouped.push(value),
            None => turns.push((key, vec![value])),
        }
    }
    turns
        .into_iter()
        .enumerate()
        .map(|(index, (_, items))| {
            let running = items.iter().any(|item| item["status"] == json!("started"));
            json!({
                "index": index + 1,
                "status": if running { "running" } else { "completed" },
                "items": items,
            })
        })
        .collect()
}

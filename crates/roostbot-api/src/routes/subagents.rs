//! 引擎子代理（批次 9a）：**只读**列出 / 查询。
//!
//! 数据模型上子代理**就是另一个线程**（ADR 0006：`threads.parent_thread_id`
//! 一列就够），所以这里不建表、不写任何东西：
//!
//! - `GET /api/v1/subagents`：列出 `parent_thread_id` 非空的线程（可按父线程过滤）；
//! - `GET /api/v1/subagents/{name}`：查一个子代理。v1 的 `name` **就是子代理线程 id**
//!   （没有单独的"名字"列，`role` 也还没落到线程上，ADR 0006 的已知缺口）；
//! - `GET /api/v1/subagents/{name}/turns`：该子代理的回合与 items（只读）。
//!
//! **契约里是 `PUT` / `DELETE /subagents/{name}`**：v1 明确不做——子代理由引擎
//! 按回合临时派生，不是用户可编辑的配置对象；把它们做成可写等于凭空造一套
//! 没有数据模型的配置面。因此本模块只注册 `GET`，写请求自然拿到 405。
//!
//! 归属过滤在存储层（`ThreadStore::list_children` 带 `user_id`），
//! 不靠 handler 事后筛：跨用户列出子代理等于泄露别人的对话。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::routing::get;
use roostbot_core::ThreadId;
use roostbot_protocol::Thread;
use roostbot_store::{HistoryProjection, ProjectionPolicy, StoredThread, ThreadStore};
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

/// 解析 `{name}`。**非法 UUID 也是 404**：不区分"格式错"与"不存在"。
fn parse_name(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>()
        .map_err(|_| ApiError::not_found_with(json!({ "code": "subagent_not_found" })))
}

/// 取一个**属于当前用户的子代理线程**。不是子代理 / 不是自己的都 404。
async fn owned_child(
    threads: &dyn ThreadStore,
    principal: &Principal,
    name: &str,
) -> Result<(ThreadId, StoredThread), ApiError> {
    let thread_id = parse_name(name)?;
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
    Ok((thread_id, stored))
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
    let (_, stored) = owned_child(state.stores.thread.as_ref(), &principal, &name).await?;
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
    let (_, stored) = owned_child(state.stores.thread.as_ref(), &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    Ok(Json(json!({
        "subagent": subagent_view(thread),
        "turns": turns_of(&stored),
    })))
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

//! 引擎子代理（批次 9a 只读 + 批次 6c 写面）。
//!
//! 数据模型上子代理**就是另一个线程**（ADR 0006：`threads.parent_thread_id`
//! 一列就够）；批次 6c 补了一张**登记表**（迁移 0026），只为三件事：短名字
//! `sa-xxxxxxxx`、并发槽位、深度/终态。线程与历史仍在线程存储里。
//!
//! - `GET /api/v1/subagents`：列出 `parent_thread_id` 非空的线程（可按父线程过滤）；
//! - `GET /api/v1/subagents/{name}`：查一个子代理（`name` = 短名字或线程 id）；
//! - `GET /api/v1/subagents/{name}/turns`：该子代理的回合与 items；
//! - `PUT /api/v1/subagents/{name}`：**编辑**子代理的 `name?/description?/persona?/model?`
//!   （形状见 dsalpha 的 `SubagentWrite`）。`version` 是读到的 `updated_at`，
//!   与当前不一致 → `409 version_conflict`。为了兼容旧的 `close` 语义，
//!   **没有请求体**（或只带 `enabled: false`）时仍然取消：
//!   已结束 → `200 {status: "finished"}`，在跑 → `200 {status: "cancelled"}`；
//! - `DELETE /api/v1/subagents/{name}`：从父线程移除——取消 + 断开关联 +
//!   删登记行，**不删子线程**（历史仍是事实），返回 `204`。可选 `?version=`
//!   与 PUT 同一套乐观并发检查。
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
use roostbot_protocol::{Thread, ThreadMetadata};
use roostbot_store::{
    HistoryProjection, ProjectionPolicy, StoredThread, SubAgentRecord, SubAgentStatus,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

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
    // issue #306：刷新恢复。按父线程列子代理（含登记表的最近状态）。
    route(Method::GET, "/api/v1/threads/{thread_id}/subagents", || {
        get(list_thread_subagents)
    }),
    route(Method::PUT, "/api/v1/subagents/{name}", || {
        put(update_subagent)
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
///
/// `version` 是乐观并发的令牌：v1 的线程没有独立的版本列，用 `updated_at`
/// 充当（PUT/DELETE 原样回传）。`description` / `persona` 存在
/// `settings.metadata` 里（见 [`ThreadMetadata`]），没设置就是 `null`。
///
/// # 对齐 dsalpha 的 `SubagentView`（`apps/web/.../api/subagents.ts`）
///
/// v1 的子代理是引擎派生的**线程**，没有 dsalpha 的 base/override 两层。这里
/// 逐字段给出**能由现有数据推导**的值，其余保持空/null（不编造）：
///
/// - `kind = custom`、`base = null`：没有 base 定义可继承，`custom` 是前端词汇里
///   唯一自洽的取值；
/// - `edited = false` / `user_fields = []`：没有 override 行；
/// - `instructions` 用 `persona`（v1 唯一可写的人格文本），没有就是空串；
/// - `tools` / `preferred_*` / `available_to` 都是 `[]`：没有 per-subagent 配置列；
/// - `connectors = false` / `brokerages = "off"` / `memory = false`：同上，且 v1
///   明确不做券商；
/// - `updated_by` / `updated_thread_*` / `file` = `null`：没有审计与文件背书；
/// - `role` / `status` / `created_at` / `summary` 来自登记表（`subagents` 表），
///   老线程（批次 9a 种下、没有登记行）为 `null`。
fn subagent_view(thread: &Thread, record: Option<&SubAgentRecord>) -> Value {
    let metadata = thread.settings.metadata.as_ref();
    let persona = metadata.and_then(|meta| meta.persona.clone());
    json!({
        "name": thread.id.to_string(),
        "thread_id": thread.id.to_string(),
        "parent_thread_id": thread.parent_thread_id.map(|parent| parent.to_string()),
        "title": thread.title,
        "description": metadata.and_then(|meta| meta.description.clone()),
        "persona": persona,
        "model": thread.settings.model,
        "version": thread.updated_at,
        "updated_at": thread.updated_at,
        // 登记表才有的事实（深度 / 终态 / 角色 / 摘要 / 创建时间）。
        "role": record.and_then(|record| record.role.clone()),
        "status": record.map(|record| record.status.as_str()),
        "depth": record.map(|record| record.depth),
        "summary": record.and_then(|record| record.summary.clone()),
        "created_at": record.map(|record| record.created_at.clone()),
        // dsalpha `SubagentOrigin` / `SubagentView` 的目标形状。
        "source": "custom",
        "plugin": Value::Null,
        "kind": "custom",
        "edited": false,
        "user_fields": [],
        // v1 没有 instructions 列：persona 是子代理唯一的人格文本。
        "instructions": persona.unwrap_or_default(),
        "enabled": true,
        "effort": Value::Null,
        "tools": [],
        "search_provider": Value::Null,
        "search_depth": Value::Null,
        "connectors": false,
        "brokerages": "off",
        "memory": false,
        "preferred_connectors": [],
        "preferred_skills": [],
        "available_to": [],
        "base": Value::Null,
        "problems": [],
        "updated_by": Value::Null,
        "updated_thread_id": Value::Null,
        "updated_thread_title": Value::Null,
        "file": Value::Null,
    })
}

/// `limits.max_custom`：v1 **没有**创建自定义子代理的接口（没有 `POST /subagents`，
/// 子代理只由引擎派生），所以可以新建的自定义子代理上限是 0。前端据此禁用
/// "新建"入口，而不是让用户点进去撞 404。
const MAX_CUSTOM_SUBAGENTS: usize = 0;

/// 顶层外壳的静态部分：`main` / `connectors` / `skills` / `brokerages` / `limits`。
///
/// 后端**没有** dsalpha 的 base/connector/skill/brokerage 目录，所以三个集合都
/// 是空数组 / `connected: false`（诚实：不是"还没连"，是 v1 没有这个概念）；
/// `limits` 复用本模块已有的上限常量。
fn subagents_shell(state: &AppState) -> Value {
    let default_model = state.catalog.default_key();
    json!({
        // 引擎自身跑的模型 = 模型目录的默认项；没有默认（空目录）就是 null。
        "main": {
            "model": (!default_model.is_empty()).then_some(default_model),
            "effort": Value::Null,
            "search_provider": Value::Null,
            "search_depth": Value::Null,
        },
        // v1 的子代理不接受 preferred_connectors / preferred_skills：
        // 给出候选名只会让前端以为可以选，实际 PUT 会 400 `unsupported_field`。
        "connectors": [],
        "skills": [],
        // v1 明确不做券商（`features.brokerages = false`）。
        "brokerages": { "connected": false },
        "limits": {
            "max_custom": MAX_CUSTOM_SUBAGENTS,
            "description_max": DESCRIPTION_MAX,
            // v1 没有 instructions 列：用 persona 的上限（同一段可写人格文本）。
            "instructions_max_bytes": PERSONA_MAX,
        },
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
    // 行里的 role/status/created_at 只有登记表有（线程没有这几列）：每行补一次
    // `by_thread`。列表上限 50，且没有"按线程 id 批量取登记行"的存储接口；
    // 老线程（批次 9a 没有登记行）会拿到 None，那几个字段就是 null。
    let mut subagents = Vec::with_capacity(children.len());
    for thread in &children {
        let record = state.stores.subagent.by_thread(thread.id).await?;
        subagents.push(subagent_view(thread, record.as_ref()));
    }
    let mut body = subagents_shell(&state);
    body["subagents"] = Value::Array(subagents);
    body["next_cursor"] = Value::Null;
    Ok(Json(body))
}

#[derive(Debug, Default, Deserialize)]
pub struct ThreadSubagentsQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /api/v1/threads/{thread_id}/subagents`（issue #306）
///
/// 刷新恢复用：父线程打开时一次拿到它派生过的全部子代理与登记表里的最近
/// 状态，前端据此重建卡片，不必逐个子代理点开再查。归属过滤在存储层
/// （`list_children` 带 `user_id`），别人的线程只会得到空列表。
pub async fn list_thread_subagents(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(thread_id): AxumPath<String>,
    Query(query): Query<ThreadSubagentsQuery>,
) -> Result<Json<Value>, ApiError> {
    let parent = thread_id
        .parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))?;
    let children = state
        .stores
        .thread
        .list_children(
            &principal.user_id,
            Some(parent),
            normalize_limit(query.limit),
        )
        .await?;
    let mut subagents = Vec::with_capacity(children.len());
    for thread in &children {
        let record = state.stores.subagent.by_thread(thread.id).await?;
        subagents.push(subagent_view(thread, record.as_ref()));
    }
    let mut body = subagents_shell(&state);
    body["subagents"] = Value::Array(subagents);
    body["next_cursor"] = Value::Null;
    Ok(Json(body))
}

/// `GET /api/v1/subagents/{name}`
pub async fn get_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, stored, record) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    let model_messages = HistoryProjection::project(&stored.items, &ProjectionPolicy::default());
    Ok(Json(json!({
        "subagent": subagent_view(thread, record.as_ref()),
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
    let (_, stored, record) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    Ok(Json(json!({
        "subagent": subagent_view(thread, record.as_ref()),
        "turns": turns_of(&stored),
    })))
}

/// dsalpha `SubagentWrite.fields` 里 v1 能落地的字段。
///
/// dsalpha 的自定义子代理还有 `instructions` / `tools` / `connectors` 等；v1 的
/// 子代理是**线程**，没有对应的列，这些键一律 400（不静默忽略，也不编造存储）。
const EDITABLE_FIELDS: &[&str] = &[
    "name",
    "title",
    "description",
    "persona",
    "model",
    "enabled",
];
/// `description` 的长度上限（与 dsalpha `DESCRIPTION_MAX` 一致）。
const DESCRIPTION_MAX: usize = 400;
/// `persona` 没有 dsalpha 的对照上限；给一个防呆值，避免一整篇文章被塞进元数据。
const PERSONA_MAX: usize = 4_000;
/// 标题长度上限（与线程标题的实际使用一致）。
const TITLE_MAX: usize = 255;

#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    /// 读到的 `version`（= `updated_at`）；省略 = 不做乐观并发检查。
    #[serde(default)]
    pub version: Option<String>,
}

fn version_conflict() -> ApiError {
    ApiError::conflict_with(json!({ "code": "version_conflict" }))
}

/// 请求体里的版本与当前线程不一致 → 409。`None` 不检查。
fn check_version(thread: &Thread, version: Option<&str>) -> Result<(), ApiError> {
    match version {
        Some(version) if version != thread.updated_at => Err(version_conflict()),
        _ => Ok(()),
    }
}

/// `PUT /api/v1/subagents/{name}`：编辑；没有请求体 / 只带 `enabled: false` 时取消。
///
/// 编辑只认 [`EDITABLE_FIELDS`]（dsalpha `SubagentWrite.fields` 的子集，v1 有
/// 地方存的字段）。`fields` 是 dsalpha 的嵌套写法，扁平写法也接受（薄客户端）。
pub async fn update_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (thread_id, stored, record) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;

    let Some(Json(body)) = body else {
        return cancel_subagent(&state, &name, thread_id, record).await;
    };
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("请求体必须是 JSON 对象".to_owned()))?;

    check_version(thread, object.get("version").and_then(Value::as_str))?;

    // dsalpha 的 `{fields: {...}}` 与扁平字段合并成一张待写表。
    let mut flat = Map::new();
    if let Some(fields) = object.get("fields") {
        let fields = fields
            .as_object()
            .ok_or_else(|| ApiError::BadRequest("fields 必须是 JSON 对象".to_owned()))?;
        for (key, value) in fields {
            flat.insert(key.clone(), value.clone());
        }
    }
    for key in EDITABLE_FIELDS {
        if let Some(value) = object.get(*key) {
            flat.insert((*key).to_owned(), value.clone());
        }
    }
    for key in flat.keys() {
        if !EDITABLE_FIELDS.contains(&key.as_str()) {
            return Err(ApiError::bad_request_with(json!({
                "code": "unsupported_field",
                "field": key,
                "supported": EDITABLE_FIELDS,
            })));
        }
    }

    // 兼容旧 contract：`{}` 或 `{"enabled": false}` = 取消（等价 close 工具）。
    let legacy_cancel = flat.is_empty()
        || (flat.len() == 1
            && !object.contains_key("fields")
            && flat.get("enabled") == Some(&Value::Bool(false)));
    if legacy_cancel {
        return cancel_subagent(&state, &name, thread_id, record).await;
    }

    // 标题（`name` 是 dsalpha 的别称）。
    let mut next_title = thread.title.clone();
    if let Some(raw) = flat.get("name").or_else(|| flat.get("title")) {
        let value = raw
            .as_str()
            .ok_or_else(|| ApiError::BadRequest("name/title 必须是字符串".to_owned()))?
            .trim();
        if value.chars().count() > TITLE_MAX {
            return Err(ApiError::BadRequest(format!(
                "title 最多 {TITLE_MAX} 个字符"
            )));
        }
        next_title = (!value.is_empty()).then(|| value.to_owned());
    }

    // 元数据（description / persona）：null 或空串 = 清除。
    let mut settings = thread.settings.clone();
    let mut metadata = settings.metadata.clone().unwrap_or_default();
    let mut touched_metadata = false;
    if let Some(raw) = flat.get("description") {
        metadata.description = parse_optional_text(raw, "description", DESCRIPTION_MAX)?;
        touched_metadata = true;
    }
    if let Some(raw) = flat.get("persona") {
        metadata.persona = parse_optional_text(raw, "persona", PERSONA_MAX)?;
        touched_metadata = true;
    }

    if let Some(raw) = flat.get("model") {
        let model = parse_optional_text(raw, "model", 200)?;
        if let Some(model) = &model
            && !state.catalog.has_model(model)
        {
            return Err(ApiError::ModelUnavailable {
                model: model.clone(),
                reason: "unknown",
                message: format!("未知模型: {model}"),
            });
        }
        settings.model = model;
    }
    if touched_metadata {
        settings.metadata = (metadata != ThreadMetadata::default()).then_some(metadata);
    }

    if settings != thread.settings {
        state
            .stores
            .thread
            .set_settings(thread_id, settings)
            .await?;
    }
    if next_title != thread.title {
        state
            .stores
            .thread
            .update_thread(thread_id, Some(next_title), None, None)
            .await?;
    }

    let updated = state
        .stores
        .thread
        .load_thread(thread_id)
        .await?
        .ok_or_else(subagent_not_found)?;
    Ok((
        StatusCode::OK,
        Json(subagent_view(&updated, record.as_ref())),
    )
        .into_response())
}

/// 把 JSON 值解析成"可清除的文本"：`null` 或空白 → `None`；非字符串 → 400。
fn parse_optional_text(raw: &Value, field: &str, max: usize) -> Result<Option<String>, ApiError> {
    let Some(value) = raw.as_str() else {
        if raw.is_null() {
            return Ok(None);
        }
        return Err(ApiError::BadRequest(format!("{field} 必须是字符串或 null")));
    };
    let value = value.trim();
    if value.chars().count() > max {
        return Err(ApiError::BadRequest(format!("{field} 最多 {max} 个字符")));
    }
    Ok((!value.is_empty()).then(|| value.to_owned()))
}

/// 旧的 `PUT` 语义：取消（等价 `close` 工具）。
///
/// 幂等：已经结束（登记终态或没有在跑的 run）→ `200 status: finished`；
/// 在跑且取消标记打到了 → `200 status: cancelled`。子代理的终态由引擎在
/// 检查点退出后写回（与 `POST …/interrupt` 的协作式取消同一套机制）。
async fn cancel_subagent(
    state: &AppState,
    name: &str,
    thread_id: ThreadId,
    record: Option<SubAgentRecord>,
) -> Result<Response, ApiError> {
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
/// 在跑时是 **stop-then-delete**（先打协作式取消标记再拆关联），与 dsalpha
/// 的删除语义一致；`?version=` 给了就做乐观并发检查。
pub async fn remove_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<DeleteQuery>,
) -> Result<StatusCode, ApiError> {
    let (thread_id, stored, record) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    check_version(thread, query.version.as_deref())?;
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

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use roostbot_core::{RunId, TurnId, WorkspaceId};
    use roostbot_protocol::ThreadSettings;
    use roostbot_store::NewSubAgent;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-sa-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_disabled: false,
        }
    }

    fn state() -> AppState {
        AppState::builder(settings(), None).build()
    }

    async fn seed_thread(state: &AppState, owner: &str, parent: Option<ThreadId>) -> ThreadId {
        let id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id,
                    workspace_id: WorkspaceId::now(),
                    title: Some("子代理".to_owned()),
                    parent_thread_id: parent,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                owner,
            )
            .await
            .expect("种线程");
        id
    }

    async fn seed_subagent(
        state: &AppState,
        owner: &str,
        status: Option<SubAgentStatus>,
    ) -> (ThreadId, String) {
        let parent = seed_thread(state, owner, None).await;
        let thread = seed_thread(state, owner, Some(parent)).await;
        let name = roostbot_agent::SubAgentHub::next_id();
        state
            .stores
            .subagent
            .register(
                NewSubAgent {
                    name: &name,
                    thread_id: thread,
                    parent_thread_id: parent,
                    user_id: owner,
                    parent_turn_id: TurnId::now(),
                    depth: 1,
                    role: Some("research"),
                    run_id: RunId::now(),
                    turn_id: TurnId::now(),
                },
                3,
            )
            .await
            .expect("登记子代理");
        if let Some(status) = status {
            state
                .stores
                .subagent
                .finish(&name, status, Some("结论"))
                .await
                .expect("写终态");
        }
        (thread, name)
    }

    async fn caller(
        app: Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = app
            .oneshot(request.body(body).expect("请求"))
            .await
            .expect("响应");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    async fn version_of(state: &AppState, thread: ThreadId) -> String {
        state
            .stores
            .thread
            .load_thread(thread)
            .await
            .expect("读线程")
            .expect("线程存在")
            .updated_at
    }

    /// issue #306：刷新恢复接口按父线程列出子代理与登记表最近状态。
    #[tokio::test]
    async fn list_thread_subagents_returns_children_with_status() {
        let state = state();
        let (child, _name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let parent = state
            .stores
            .thread
            .load_thread(child)
            .await
            .expect("读子线程")
            .expect("子线程存在")
            .parent_thread_id
            .expect("有父线程");
        let app = crate::router::router(state.clone());

        let (status, body) = caller(
            app,
            Method::GET,
            &format!("/api/v1/threads/{parent}/subagents"),
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body={body}");
        let rows = body["subagents"].as_array().expect("subagents 数组");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["thread_id"], json!(child.to_string()));
        assert_eq!(rows[0]["parent_thread_id"], json!(parent.to_string()));
        assert_eq!(rows[0]["status"], json!("completed"));
        assert_eq!(rows[0]["role"], json!("research"));
        assert!(body.get("next_cursor").is_some());
    }

    /// 1) PUT 编辑 description / persona / model，并返回 dsalpha 的视图字段。
    #[tokio::test]
    async fn put_edits_metadata_and_model_and_returns_the_view() {
        let state = state();
        let (thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let version = version_of(&state, thread).await;
        let app = crate::router::router(state.clone());

        let (status, body) = caller(
            app,
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            Some("alice"),
            Some(json!({
                "version": version,
                "fields": {
                    "name": "估值助手",
                    "description": "只做估值",
                    "persona": "谨慎、先给假设",
                    "model": "echo",
                }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body={body}");
        assert_eq!(body["title"], json!("估值助手"));
        assert_eq!(body["description"], json!("只做估值"));
        assert_eq!(body["persona"], json!("谨慎、先给假设"));
        assert_eq!(body["model"], json!("echo"));
        assert_eq!(body["thread_id"], json!(thread.to_string()));

        // 真写进了线程设置，不是只在响应里拼的。
        let stored = state
            .stores
            .thread
            .load_thread(thread)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.settings.model.as_deref(), Some("echo"));
        let metadata = stored.settings.metadata.expect("元数据");
        assert_eq!(metadata.description.as_deref(), Some("只做估值"));
        assert_eq!(metadata.persona.as_deref(), Some("谨慎、先给假设"));
    }

    /// 2) 未知字段 → 400 `unsupported_field`（不静默忽略）。
    #[tokio::test]
    async fn put_refuses_fields_v1_cannot_store() {
        let state = state();
        let (_thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let app = crate::router::router(state);

        let (status, body) = caller(
            app,
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            Some("alice"),
            Some(json!({ "fields": { "instructions": "很大一段" } })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["detail"]["code"], json!("unsupported_field"));
        assert_eq!(body["detail"]["field"], json!("instructions"));
    }

    /// 3) 版本不一致 → 409 `version_conflict`。
    #[tokio::test]
    async fn put_refuses_a_stale_version() {
        let state = state();
        let (_thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let app = crate::router::router(state);

        let (status, body) = caller(
            app,
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            Some("alice"),
            Some(json!({ "version": "2000-01-01T00:00:00Z", "fields": { "description": "x" } })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["detail"]["code"], json!("version_conflict"));
    }

    /// 4) 别人的子代理 → 404（不区分"不存在"）。
    #[tokio::test]
    async fn put_and_delete_other_users_subagent_are_404() {
        let state = state();
        let (_thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let app = crate::router::router(state);

        let (status, body) = caller(
            app.clone(),
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            Some("bob"),
            Some(json!({ "fields": { "description": "偷看" } })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["detail"]["code"], json!("subagent_not_found"));

        let (status, _) = caller(
            app,
            Method::DELETE,
            &format!("/api/v1/subagents/{name}"),
            Some("bob"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// 5) 未授权 → 401。
    #[tokio::test]
    async fn put_requires_a_bearer() {
        let state = state();
        let (_thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let app = crate::router::router(state);
        let (status, _) = caller(
            app,
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            None,
            Some(json!({ "fields": { "description": "x" } })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// 6) DELETE：在跑的子代理是 stop-then-delete（204 + 登记行删除 + 解除父子）。
    #[tokio::test]
    async fn delete_on_a_running_subagent_stops_then_detaches() {
        let state = state();
        let (thread, name) = seed_subagent(&state, USER, None).await;
        let app = crate::router::router(state.clone());

        let (status, _) = caller(
            app,
            Method::DELETE,
            &format!("/api/v1/subagents/{name}"),
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(state.stores.subagent.get(&name).await.unwrap().is_none());
        let stored = state
            .stores
            .thread
            .load_thread(thread)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.parent_thread_id, None, "解除父子关联");
    }

    /// 7) DELETE 带过期 version → 409；线程与登记行不变。
    #[tokio::test]
    async fn delete_refuses_a_stale_version() {
        let state = state();
        let (_thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let app = crate::router::router(state.clone());

        let (status, body) = caller(
            app,
            Method::DELETE,
            &format!("/api/v1/subagents/{name}?version=stale"),
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["detail"]["code"], json!("version_conflict"));
        assert!(state.stores.subagent.get(&name).await.unwrap().is_some());
    }

    /// 8) 旧语义兼容：没有请求体 = 取消；已结束幂等 `finished`。
    #[tokio::test]
    async fn put_without_a_body_keeps_the_cancel_semantics() {
        let state = state();
        let (_thread, name) = seed_subagent(&state, USER, Some(SubAgentStatus::Completed)).await;
        let app = crate::router::router(state);
        let (status, body) = caller(
            app,
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], json!("finished"));
    }
}

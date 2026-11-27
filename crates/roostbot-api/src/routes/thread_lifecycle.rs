//! 批次 3.5：线程生命周期与回合中断的 HTTP 面。
//!
//! 覆盖 16 条新路由（线程 CRUD、interrupt、反馈、状态/分享、已读/市场观察/
//! 定时唤醒/liveness）。已有的 `GET /threads/{id}`、`POST …/messages`、
//! `GET …/events` 仍在 `routes/threads.rs`，两个模块通过 [`owned_thread_id`]
//! 共用同一套归属/软删判定，不各写一份 404 逻辑。
//!
//! 几个刻意的取舍：
//! - **interrupt 是协作式的**：这里只设置 `Cancels` 里的 flag 并回 202；
//!   引擎在检查点退出，终态（`cancelled`）由 SSE 的 `turn_completed` 与
//!   `runs.status` 表达。已结束的回合再打一次是 **200 `finished`**（幂等）。
//! - **分享码只生成一次**：先按 `thread_id` 找已有链接，找到就复用；迁移
//!   `0019` 的部分唯一索引兜底，应用层不可能给同一线程造出第二个 code。
//! - **列表游标**是 `(updated_at, id)` 的编码，不是 offset：新线程插到最前面
//!   也不会让第二页漏行。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use chrono::{SecondsFormat, Utc};
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::item::ThreadSettings;
use roostbot_protocol::{Thread, TurnStatus};
use roostbot_store::{
    DeleteOutcome, NewFeedback, NewShareLink, ShareLink, ShareLinkPatch, StoreError, ThreadCursor,
    ThreadSummary, Wakeup,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::artifacts::generate_share_code;
use crate::auth::{Principal, plan_tier};
use crate::error::ApiError;
use crate::routes::workspaces::{ensure_home_workspace, workspace_for};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

/// 分享码碰撞重试次数（与 `routes/share_links.rs` 一致）。
const CODE_ATTEMPTS: usize = 3;

pub const ROUTES: &[Route] = &[
    // 静态路径放在参数路径之前：`/threads/dispatches/liveness` 不会被
    // `/threads/{thread_id}` 吃掉（axum 本身也优先静态段，这里只是更易读）。
    route(Method::GET, "/api/v1/threads/dispatches/liveness", || {
        get(dispatches_liveness)
    }),
    route(Method::GET, "/api/v1/threads", || get(list_threads)),
    route(Method::POST, "/api/v1/threads", || post(create_thread)),
    route(Method::PATCH, "/api/v1/threads/{thread_id}", || {
        patch(patch_thread)
    }),
    route(Method::DELETE, "/api/v1/threads/{thread_id}", || {
        delete(delete_thread)
    }),
    route(
        Method::POST,
        "/api/v1/threads/{thread_id}/turns/{turn_id}/interrupt",
        || post(interrupt_turn),
    ),
    // P1：dsalpha 对话页的控制面 —— 只读 turn 列表 + 线程级取消。
    route(Method::GET, "/api/v1/threads/{thread_id}/turns", || {
        get(list_turns)
    }),
    route(Method::POST, "/api/v1/threads/{thread_id}/cancel", || {
        post(cancel_thread)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}/feedback", || {
        get(get_feedback)
    }),
    route(Method::POST, "/api/v1/threads/{thread_id}/feedback", || {
        post(put_feedback)
    }),
    route(
        Method::DELETE,
        "/api/v1/threads/{thread_id}/feedback",
        || delete(delete_feedback),
    ),
    route(Method::GET, "/api/v1/threads/{thread_id}/status", || {
        get(get_status)
    }),
    // 后台交棒命令列表。前端 `fetchCommands` 读 `{thread_id, commands}`；本部署
    // 还没有"列出 + 停止"的完整面，所以是**诚实的空列表**（见 handler）。
    route(Method::GET, "/api/v1/threads/{thread_id}/commands", || {
        get(list_commands)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}/share", || {
        get(get_share)
    }),
    route(Method::POST, "/api/v1/threads/{thread_id}/share", || {
        post(create_share)
    }),
    route(Method::POST, "/api/v1/threads/{thread_id}/seen", || {
        post(mark_seen)
    }),
    route(
        Method::GET,
        "/api/v1/threads/{thread_id}/market-watch",
        || get(market_watch),
    ),
    route(Method::GET, "/api/v1/threads/{thread_id}/wakeups", || {
        get(list_wakeups)
    }),
    route(
        Method::POST,
        "/api/v1/threads/{thread_id}/wakeups/cancel",
        || post(cancel_wakeups),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

// ---------------------------------------------------------------- 错误

/// 线程不存在 / 不属于当前用户 / 已软删：统一 404，不泄露存在性。
///
/// 实现只有一处（[`crate::turn::thread_not_found`]）：HTTP 面与起回合路径
/// 必须给出同一个错误码，否则前端要按入口分叉。
#[must_use]
pub fn thread_not_found(thread_id: ThreadId) -> ApiError {
    crate::turn::thread_not_found(thread_id)
}

fn thread_busy(thread_id: ThreadId) -> ApiError {
    ApiError::conflict_with(json!({
        "code": "thread_busy",
        "thread_id": thread_id.to_string(),
        "hint": "等当前回合结束，或先 interrupt",
    }))
}

fn turn_not_found(thread_id: ThreadId, turn_id: &str) -> ApiError {
    ApiError::not_found_with(json!({
        "code": "turn_not_found",
        "thread_id": thread_id.to_string(),
        "turn_id": turn_id,
    }))
}

fn invalid_rating() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_rating",
        "allowed": ["up", "down"],
    }))
}

// ---------------------------------------------------------------- 共用助手

fn parse_thread_id(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))
}

fn parse_turn_id(raw: &str) -> Result<roostbot_core::TurnId, ApiError> {
    raw.parse::<roostbot_core::TurnId>()
        .map_err(|_| ApiError::BadRequest("turn_id 不是合法 UUID".to_owned()))
}

/// 当前用户拥有的、未删除的线程。
///
/// 404 而不是 403：与 `GET /threads/{id}` 的既有约定一致——不区分
/// 「不存在」与「无权查看」，避免被当成存在性探针。
pub async fn owned_thread_id(
    state: &AppState,
    principal: &Principal,
    thread_id: &ThreadId,
) -> Result<(), ApiError> {
    match state.stores.thread.owner(*thread_id).await? {
        Some(owner) if owner == principal.user_id => Ok(()),
        _ => Err(thread_not_found(*thread_id)),
    }
}

async fn owned_thread(
    state: &AppState,
    principal: &Principal,
    thread_id: &ThreadId,
) -> Result<Thread, ApiError> {
    owned_thread_id(state, principal, thread_id).await?;
    let stored = state
        .stores
        .thread
        .load(*thread_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => thread_not_found(*thread_id),
            other => other.into(),
        })?;
    stored.thread.ok_or_else(|| thread_not_found(*thread_id))
}

fn normalize_limit(raw: Option<u32>) -> usize {
    let limit = raw
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(50);
    limit.clamp(1, 200)
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 游标编码：`<thread_id>:<updated_at>`。UUID 不含 `:`，所以 `split_once` 稳定。
fn encode_cursor(summary: &ThreadSummary) -> String {
    format!("{}:{}", summary.thread.id, summary.thread.updated_at)
}

fn decode_cursor(raw: &str) -> Result<ThreadCursor, ApiError> {
    let (id, updated_at) = raw
        .split_once(':')
        .ok_or_else(|| ApiError::BadRequest("cursor 格式不合法".to_owned()))?;
    Ok(ThreadCursor {
        id: id
            .parse::<ThreadId>()
            .map_err(|_| ApiError::BadRequest("cursor 格式不合法".to_owned()))?,
        updated_at: updated_at.to_owned(),
    })
}

/// 统一的线程 JSON：协议对象 + 生命周期列（前端列表要显示归档/未读）。
async fn thread_json(
    state: &AppState,
    principal: &Principal,
    summary: &ThreadSummary,
) -> Result<Value, ApiError> {
    let seen = state
        .stores
        .thread_meta
        .seen(summary.thread.id, &principal.user_id)
        .await?
        .unwrap_or(0);
    let mut value = serde_json::to_value(&summary.thread)
        .map_err(|err| ApiError::Internal(format!("线程序列化失败: {err}")))?;
    // P0.0 形状契约：dsalpha 的 `Thread` 主键叫 `thread_id`（我们协议里叫
    // `id`）。`id` 保留（旧消费方），`thread_id` 是别名——P2.2 再决定要不要
    // 把 `id` 去掉。
    value["thread_id"] = json!(summary.thread.id.to_string());
    value["archived"] = json!(summary.archived);
    value["last_seen_item_seq"] = json!(seen);
    Ok(value)
}

fn feedback_json(feedback: &roostbot_store::Feedback) -> Value {
    json!({
        "thread_id": feedback.thread_id.to_string(),
        "rating": feedback.rating,
        "comment": feedback.comment,
        "item_id": feedback.item_id.map(|id| id.to_string()),
        "created_at": feedback.created_at,
        "updated_at": feedback.updated_at,
    })
}

fn wakeup_json(wakeup: &Wakeup) -> Value {
    json!({
        "id": wakeup.id.to_string(),
        "fire_at": wakeup.fire_at,
        "prompt": wakeup.prompt,
        "status": wakeup.status.as_str(),
    })
}

/// 线程分享状态，形状按前端 `ThreadShareStatus`
/// （`apps/web/src/types/api.ts`）：`{is_shared, share_token, share_url, permissions}`。
///
/// - **未分享 / 已撤销 → `is_shared:false`，不是 404**：`ThreadSharePanel` 把
///   读失败当错误面板，只有 200 + false 才显示"分享"开关。
/// - `share_url` 是**页面路由** `/s/<code>`（前端拼 `window.location.origin`
///   后复制），不是 `/api/v1/public/shared/<code>` 这个 API 路径。
/// - `permissions`：v1 的线程分享是匿名只读页；`allow_files` / `allow_download`
///   还没有按链接落地的开关（文件授权是 `/share-links` 的独立面），所以恒为
///   false——**不回显请求里的值**，避免 UI 显示一个并未生效的开关。
fn share_json(link: Option<&ShareLink>) -> Value {
    let active = link.filter(|link| link.is_active());
    json!({
        "is_shared": active.is_some(),
        "share_token": active.map(|link| link.code.clone()).unwrap_or_default(),
        "share_url": active
            .map(|link| format!("/s/{}", link.code))
            .unwrap_or_default(),
        "permissions": { "allow_files": false, "allow_download": false },
    })
}

// ---------------------------------------------------------------- 线程 CRUD

#[derive(Debug, Default, Deserialize)]
pub struct ListThreadsQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    /// 上一页最后一条的 `(updated_at, id)` 编码。
    #[serde(default)]
    pub cursor: Option<String>,
    /// 默认只列未归档。
    #[serde(default)]
    pub archived: Option<bool>,
}

/// `GET /api/v1/threads?limit=&cursor=&archived=`
pub async fn list_threads(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListThreadsQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = normalize_limit(query.limit);
    let cursor = query.cursor.as_deref().map(decode_cursor).transpose()?;
    // 多取一条判断还有没有下一页。
    let summaries = state
        .stores
        .thread
        .list_page(
            &principal.user_id,
            limit + 1,
            cursor,
            query.archived.unwrap_or(false),
        )
        .await?;
    let has_more = summaries.len() > limit;
    let page = &summaries[..summaries.len().min(limit)];

    let mut items = Vec::with_capacity(page.len());
    for summary in page {
        items.push(thread_json(&state, &principal, summary).await?);
    }
    let next_cursor = has_more.then(|| encode_cursor(&page[page.len() - 1]));

    // `threads` 是 dsalpha `ThreadsResponse` 的键（P0.0 形状契约）；`items`
    // 是既有键，保留给旧消费方。`total` / `offset` 还没有诚实来源（游标分页、
    // 没有 count 查询），P2.2 再补——现在不填假数字。
    Ok(Json(json!({
        "items": &items,
        "threads": items,
        "next_cursor": next_cursor,
        "limit": limit,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateThreadBody {
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// 只在创建时选定；之后不可改（与 `start_turn` 的不可变语义一致）。
    #[serde(default)]
    pub model: Option<String>,
}

/// `POST /api/v1/threads` → 201 + `Content-Location`。
pub async fn create_thread(
    State(state): State<AppState>,
    principal: Principal,
    body: Option<Json<CreateThreadBody>>,
) -> Result<Response, ApiError> {
    let body = body.map_or_else(CreateThreadBody::default, |Json(body)| body);

    let workspace = match body.workspace_id.as_deref() {
        Some(raw) => workspace_for(&state, &principal, raw).await?,
        None => ensure_home_workspace(&state, &principal).await?,
    };
    let title = body
        .title
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let model = body
        .model
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    // 与 start_turn 同一套目录/tier 校验：非法模型不该留下空线程。
    if let Some(model) = model.as_deref() {
        let plan = plan_tier(state.stores.user.as_ref(), &principal).await;
        state
            .catalog
            .resolve_for(model, plan)
            .map_err(|err| crate::turn::model_unavailable(model, &err))?;
    }

    let thread_id = ThreadId::now();
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: workspace.id,
                title,
                parent_thread_id: None,
                bot_id: None,
                settings: ThreadSettings {
                    model,
                    ..ThreadSettings::default()
                },
                updated_at: String::new(),
            },
            &principal.user_id,
        )
        .await?;

    let thread = owned_thread(&state, &principal, &thread_id).await?;
    let summary = ThreadSummary {
        thread,
        archived: false,
    };
    let mut response = (
        StatusCode::CREATED,
        Json(thread_json(&state, &principal, &summary).await?),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&format!("/api/v1/threads/{thread_id}"))
            .expect("location 是合法头值"),
    );
    Ok(response)
}

/// 省略 = 不改；`null` = 清空；字符串 = 写入。
///
/// 三态必须用 `Option<Option<T>>` 表达（serde 没有别的形状能区分「字段缺失」
/// 与「显式 null」），clippy 的 `option_option` 在此是误报。
#[allow(clippy::option_option)]
fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Default, Deserialize)]
pub struct PatchThreadBody {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub title: Option<Option<String>>,
    #[serde(default)]
    pub archived: Option<bool>,
    // 模型刻意不在字段里：换模型 = 新线程（与 start_turn 的 409 语义一致）。
}

/// `PATCH /api/v1/threads/{id}`：改标题 / 归档。
pub async fn patch_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Json(body): Json<PatchThreadBody>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;

    let title = body.title.map(|title| {
        title
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    });
    let summary = state
        .stores
        .thread
        .update_thread(thread_id, title, body.archived)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => thread_not_found(thread_id),
            other => other.into(),
        })?;
    Ok(Json(thread_json(&state, &principal, &summary).await?))
}

/// `DELETE /api/v1/threads/{id}`：软删；有 running 回合 → 409 `thread_busy`。
pub async fn delete_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<StatusCode, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    match state.stores.thread.soft_delete(thread_id).await? {
        DeleteOutcome::Deleted => {
            // 软删不会触发外键的 `on delete set null`：主会话指向一条已删线程
            // 会让 UI 点进去 404（批次 6d），所以显式清空。失败不拦删除
            // （线程已经删了，重试也拿不到它），只记日志。
            match state.stores.bots.clear_primary_thread(thread_id).await {
                Ok(0) => {}
                Ok(cleared) => {
                    tracing::info!(%thread_id, cleared, "已清空指向该线程的 bot 主会话");
                }
                Err(err) => {
                    tracing::warn!(%thread_id, error = %err, "清空 bot 主会话失败");
                }
            }
            Ok(StatusCode::NO_CONTENT)
        }
        DeleteOutcome::Busy => Err(thread_busy(thread_id)),
        DeleteOutcome::NotFound => Err(thread_not_found(thread_id)),
    }
}

// ---------------------------------------------------------------- 中断

/// `POST /api/v1/threads/{id}/turns/{turn_id}/interrupt`
///
/// 202 `{run_id, state: "cancelling"}`；已结束的回合 200 `{state: "finished"}`；
/// 找不到 turn / 不是自己的线程 → 404 `turn_not_found` / `thread_not_found`。
pub async fn interrupt_turn(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_thread, raw_turn)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    let turn_id = parse_turn_id(&raw_turn)?;
    owned_thread_id(&state, &principal, &thread_id).await?;

    if let Some(run_id) = state.cancels.cancel_for_turn(thread_id, turn_id) {
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "run_id": run_id,
                "thread_id": thread_id,
                "turn_id": turn_id,
                "state": "cancelling",
            })),
        )
            .into_response());
    }

    // 不在本进程的登记表里：查存储区分「已结束」与「不存在」。
    match state.stores.thread.run_for_turn(thread_id, turn_id).await? {
        Some(run) if run.status == TurnStatus::Running => Err(thread_busy(thread_id)),
        Some(run) => Ok((
            StatusCode::OK,
            Json(json!({
                "run_id": run.run_id,
                "thread_id": thread_id,
                "turn_id": turn_id,
                "state": "finished",
                "status": run.status,
            })),
        )
            .into_response()),
        None => Err(turn_not_found(thread_id, &raw_turn)),
    }
}

// ---------------------------------------------------------------- turns / cancel

/// `GET /api/v1/threads/{id}/turns` —— 前端编辑 / 重生成要的 turn 边界。
///
/// 形状按 dsalpha 的 `fetchThreadTurns`（`utils/api/messages.ts`）：
/// `{thread_id, turns: [{turn_index, edit_checkpoint_id, regenerate_checkpoint_id}]}`。
///
/// **诚实子集**：我们还没有 checkpoint 机制（编辑/重生成要 fork 的锚点），
/// 所以两个 checkpoint id 都给 `null` —— 不编造 id。前端读到 null 会拒绝
/// 编辑/重生成（`streamEdit` 显式判空），而不是带着假 id 发一个失败请求。
pub async fn list_turns(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let stored = state
        .stores
        .thread
        .load(thread_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => thread_not_found(thread_id),
            other => other.into(),
        })?;
    // 分组逻辑与 `GET /threads/{id}` 的 `turns` 同一份（PG 没有 turns 表）。
    let turns: Vec<Value> = crate::routes::threads::derive_turns(&stored.turns, &stored.items)
        .into_iter()
        .map(|turn| {
            json!({
                "turn_id": turn.id.to_string(),
                "turn_index": turn.index,
                "status": turn.status,
                "edit_checkpoint_id": Value::Null,
                "regenerate_checkpoint_id": Value::Null,
            })
        })
        .collect();
    Ok(Json(json!({
        "thread_id": thread_id.to_string(),
        "turns": turns,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct CancelQuery {
    /// 指定要取消的 run（前端 Stop 流程会带上，避免误杀下一回合）。
    #[serde(default)]
    pub run_id: Option<String>,
}

fn cancel_outcome(
    thread_id: ThreadId,
    cancelled: bool,
    no_op: Option<&str>,
    message: &str,
) -> Response {
    let mut body = json!({
        "cancelled": cancelled,
        "thread_id": thread_id.to_string(),
        "message": message,
    });
    if let Some(state) = no_op {
        body["state"] = json!(state);
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// `POST /api/v1/threads/{id}/cancel[?run_id=…]` —— 线程级取消别名。
///
/// 语义（对齐 dsalpha 的 `cancelWorkflow` / `CancelOutcome`）：
/// - 有在跑的 run → 触发现有的协作式取消（`Cancels::cancel_run`），
///   `200 {cancelled: true}`；
/// - 没有在跑的 run → **200 幂等**，`{cancelled: false, state: "no_active_run"}`，
///   绝不 404（前端把 404 当错误弹 toast）；
/// - 指定了 `run_id` 但线程在跑的是另一个 → `cancelled: false, state:
///   "another_run_active"`（用户以为停掉的回合可能还在跑，不能假装成功）。
pub async fn cancel_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Query(query): Query<CancelQuery>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let requested = match query.run_id.as_deref() {
        Some(raw) => Some(
            raw.parse::<RunId>()
                .map_err(|_| ApiError::BadRequest("run_id 不是合法 UUID".to_owned()))?,
        ),
        None => None,
    };
    let active = state.stores.thread.running_run(thread_id).await?;

    let dispatched = |run_id: RunId| -> Response {
        if state.cancels.cancel_run(run_id) {
            cancel_outcome(thread_id, true, None, "已请求取消在跑的回合")
        } else {
            // 登记表里没有这面 flag：run 可能刚结束，或由别的副本执行。
            // 不谎报 cancelled=true —— 前端据此决定要不要提示"没停住"。
            cancel_outcome(
                thread_id,
                false,
                Some("run_not_found"),
                "该 run 不在本进程的取消登记表里（可能刚结束或由其它副本执行）",
            )
        }
    };

    Ok(match (requested, active) {
        (Some(requested), Some(active)) if requested == active => dispatched(requested),
        (Some(_), Some(_)) => cancel_outcome(
            thread_id,
            false,
            Some("another_run_active"),
            "线程上在跑的是另一个 run，本次未取消",
        ),
        (Some(_) | None, None) => cancel_outcome(
            thread_id,
            false,
            Some("no_active_run"),
            "线程当前没有在跑的回合，无需取消",
        ),
        (None, Some(active)) => dispatched(active),
    })
}

// ---------------------------------------------------------------- 反馈

#[derive(Debug, Deserialize)]
pub struct FeedbackBody {
    pub rating: String,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub item_id: Option<String>,
}

/// `GET /api/v1/threads/{id}/feedback`
///
/// 没有反馈时返回空对象 `{}`（不是 404：列表页要能无脑渲染）。
pub async fn get_feedback(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    Ok(Json(
        state
            .stores
            .thread_meta
            .feedback(thread_id, &principal.user_id)
            .await?
            .as_ref()
            .map_or_else(|| json!({}), feedback_json),
    ))
}

/// `POST /api/v1/threads/{id}/feedback`：覆盖写，不是 409。
pub async fn put_feedback(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Json(body): Json<FeedbackBody>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let rating = body.rating.trim().to_ascii_lowercase();
    if rating != "up" && rating != "down" {
        return Err(invalid_rating());
    }
    let item_id = body
        .item_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| ApiError::BadRequest("item_id 不是合法 UUID".to_owned()))?;
    let comment = body
        .comment
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());

    let feedback = state
        .stores
        .thread_meta
        .set_feedback(NewFeedback {
            thread_id,
            user_id: principal.user_id,
            rating,
            comment,
            item_id,
        })
        .await?;
    Ok(Json(feedback_json(&feedback)))
}

/// `DELETE /api/v1/threads/{id}/feedback`：幂等，204。
pub async fn delete_feedback(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<StatusCode, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    state
        .stores
        .thread_meta
        .delete_feedback(thread_id, &principal.user_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- 状态 / 分享

/// `GET /api/v1/threads/{id}/status`
pub async fn get_status(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    let thread = owned_thread(&state, &principal, &thread_id).await?;
    let thread_stats = state.stores.thread.stats(thread_id).await?;
    let running_run_id = state.stores.thread.running_run(thread_id).await?;
    let last_seen_item_seq = state
        .stores
        .thread_meta
        .seen(thread_id, &principal.user_id)
        .await?
        .unwrap_or(0);

    Ok(Json(json!({
        "thread_id": thread_id,
        "status": if running_run_id.is_some() { "running" } else { "idle" },
        "running_run_id": running_run_id,
        "item_count": thread_stats.item_count,
        "last_activity_at": thread_stats
            .last_activity_at
            .unwrap_or_else(|| thread.updated_at.clone()),
        "last_seen_item_seq": last_seen_item_seq,
    })))
}

/// `GET /api/v1/threads/{id}/commands` —— 线程的后台（交棒）命令列表。
///
/// 前端唯一的消费者是 `fetchCommands`（`ChatAgent/utils/api/threads.ts`），它读
/// `CommandsResponse = {thread_id, commands: CommandRun[]}`：托盘里那些"工具返回
/// 后仍在跑"的 Bash/ExecuteCode 行。**不是斜杠命令**——斜杠命令由 `useSkills`
/// 从 `GET /skills` 的 `command` 字段合成，与这里无关。
///
/// 本部署只把交棒写进 `command_jobs` 账本（worker 的 watcher 负责回写 item），
/// 还没有 `commands/{id}/stop` 与命令日志文件这两块面；在托盘里列出可"停止"的
/// 行会让每个 Stop 都是 404。因此这里返回**诚实的空列表**：200 + 空数组，让
/// 托盘安静地什么都不显示（探针里的 404 消失），而不是伪造 `CommandRun`。
///
/// 没有技能 → 也走到这里：仍然是空数组（从不 404）。
pub async fn list_commands(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    Ok(Json(json!({
        "thread_id": thread_id.to_string(),
        "commands": [],
    })))
}

/// `GET /api/v1/threads/{id}/share` —— 分享状态。
///
/// **未分享 / 已撤销 → 200 + `is_shared:false`**（不是 404）：前端把 404 当
/// "加载失败"，面板会显示错误而不是分享开关。形状见 [`share_json`]。
pub async fn get_share(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let link = state
        .stores
        .share_links
        .get_by_thread(thread_id.as_uuid())
        .await?;
    Ok(Json(share_json(link.as_ref())))
}

/// `POST /api/v1/threads/{id}/share` 的请求体。
///
/// 形状按前端 `updateThreadSharing`：`{is_shared, permissions?}`。
/// 缺 body（老调用方）或缺 `is_shared` 时按"分享"处理，与旧行为一致。
#[derive(Debug, Default, Deserialize)]
pub struct ThreadShareBody {
    #[serde(default)]
    pub is_shared: Option<bool>,
    /// 前端会发 `allow_files` / `allow_download`；v1 线程分享是只读页，还没有
    /// 按链接落地的文件权限，收到但**不落库、不回显**（见 [`share_json`]）。
    #[serde(default)]
    pub permissions: Option<Value>,
}

/// `POST /api/v1/threads/{id}/share` —— 打开 / 撤销分享。
///
/// - `is_shared:true`（或省略）：**幂等**，已有就复用同一个 code，撤销过的恢复；
/// - `is_shared:false`：撤销（`revoked_at` 置位，公开页立即 404）。没有链接时
///   仍然 200 + `is_shared:false`——"它本来就没分享"是成功状态，不是 404。
pub async fn create_share(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    body: Option<Json<ThreadShareBody>>,
) -> Result<Json<Value>, ApiError> {
    let body = body.map_or_else(ThreadShareBody::default, |Json(body)| body);
    let thread_id = parse_thread_id(&raw_thread)?;
    let thread = owned_thread(&state, &principal, &thread_id).await?;
    let existing = state
        .stores
        .share_links
        .get_by_thread(thread_id.as_uuid())
        .await?;

    // `is_shared:false` = 撤销；本来就没分享 → 幂等成功。
    if body.is_shared == Some(false) {
        let Some(existing) = existing else {
            return Ok(Json(share_json(None)));
        };
        if !existing.is_active() {
            return Ok(Json(share_json(Some(&existing))));
        }
        let revoked = state
            .stores
            .share_links
            .update(
                &existing.code,
                ShareLinkPatch {
                    title: None,
                    revoked: Some(true),
                },
            )
            .await?;
        return Ok(Json(match revoked.as_ref() {
            // 行没了（并发删线程等）：状态就是"未分享"，不拿旧的 active 行糊弄。
            Some(link) => share_json(Some(link)),
            None => share_json(None),
        }));
    }

    // 已有链接：撤销过的顺手恢复，code 不变。
    if let Some(existing) = existing {
        let link = if existing.is_active() {
            existing
        } else {
            state
                .stores
                .share_links
                .update(
                    &existing.code,
                    ShareLinkPatch {
                        title: None,
                        revoked: Some(false),
                    },
                )
                .await?
                .unwrap_or(existing)
        };
        return Ok(Json(share_json(Some(&link))));
    }

    // 工作区：线程自身的工作区；遗留行没有工作区时落到 home。
    let workspace_id = if thread.workspace_id.as_uuid().is_nil() {
        ensure_home_workspace(&state, &principal)
            .await?
            .id
            .as_uuid()
    } else {
        thread.workspace_id.as_uuid()
    };

    for _ in 0..CODE_ATTEMPTS {
        let new = NewShareLink {
            code: generate_share_code(),
            workspace_id,
            thread_id: Some(thread_id.as_uuid()),
            created_by: principal.user_id.clone(),
            title: thread.title.clone(),
        };
        match state.stores.share_links.create(new).await {
            Ok(link) => return Ok(Json(share_json(Some(&link)))),
            Err(StoreError::Conflict(_)) => {
                // 可能是分享码碰撞，也可能是并发 POST 已经建了同一线程的链接：
                // 后者直接复用，前者换码重试。
                if let Some(existing) = state
                    .stores
                    .share_links
                    .get_by_thread(thread_id.as_uuid())
                    .await?
                {
                    return Ok(Json(share_json(Some(&existing))));
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(ApiError::Conflict("分享码连续冲突，请稍后重试".to_owned()))
}

// ---------------------------------------------------------------- 其他

#[derive(Debug, Deserialize)]
pub struct SeenBody {
    pub last_seen_item_seq: u64,
}

/// `POST /api/v1/threads/{id}/seen` → 204。
pub async fn mark_seen(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Json(body): Json<SeenBody>,
) -> Result<StatusCode, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    state
        .stores
        .thread_meta
        .set_seen(thread_id, &principal.user_id, body.last_seen_item_seq)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/threads/{id}/market-watch`：v1 空列表也算合法。
pub async fn market_watch(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let symbols = state
        .stores
        .thread_meta
        .market_watch(thread_id, &principal.user_id)
        .await?;
    Ok(Json(json!({ "symbols": symbols })))
}

/// `GET /api/v1/threads/{id}/wakeups`
pub async fn list_wakeups(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let wakeups = state
        .stores
        .thread_meta
        .list_wakeups(thread_id, &principal.user_id)
        .await?;
    let items: Vec<Value> = wakeups.iter().map(wakeup_json).collect();
    Ok(Json(json!({ "items": items, "next_cursor": null })))
}

#[derive(Debug, Default, Deserialize)]
pub struct CancelWakeupsBody {
    #[serde(default)]
    pub ids: Option<Vec<String>>,
    #[serde(default)]
    pub all: Option<bool>,
}

/// `POST /api/v1/threads/{id}/wakeups/cancel`：`{ids?}` 或 `{all: true}`。
pub async fn cancel_wakeups(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    body: Option<Json<CancelWakeupsBody>>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let body = body.map_or_else(CancelWakeupsBody::default, |Json(body)| body);
    let all = body.all.unwrap_or(false);
    let ids = body
        .ids
        .map(|ids| {
            ids.iter()
                .map(|raw| {
                    Uuid::parse_str(raw.trim())
                        .map_err(|_| ApiError::BadRequest("ids 里有非法 UUID".to_owned()))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    if !all && ids.as_ref().is_none_or(Vec::is_empty) {
        return Err(ApiError::BadRequest(
            "必须给 ids，或显式传 all: true".to_owned(),
        ));
    }
    let cancelled = state
        .stores
        .thread_meta
        .cancel_wakeups(thread_id, &principal.user_id, ids.as_deref(), all)
        .await?;
    Ok(Json(json!({ "cancelled": cancelled })))
}

/// `GET /api/v1/threads/dispatches/liveness`
pub async fn dispatches_liveness(
    State(state): State<AppState>,
    _principal: Principal,
) -> Json<Value> {
    Json(json!({
        "alive": true,
        "workers": state.admission.in_flight_turns(),
        "now": now_rfc3339(),
    }))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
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
            data_dir: std::env::temp_dir().join(format!("roostbot-threads-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    async fn fixture() -> (AppState, Principal, ThreadId) {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal {
            user_id: USER.to_owned(),
        };
        let workspace = ensure_home_workspace(&state, &principal)
            .await
            .expect("home 工作区");
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: Some("分享测试".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                &principal.user_id,
            )
            .await
            .expect("建线程");
        (state, principal, thread_id)
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        serde_json::from_slice(&body).expect("JSON")
    }

    async fn get(state: &AppState, uri: &str) -> axum::response::Response {
        crate::router::router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求")
    }

    async fn post_json(state: &AppState, uri: &str, body: &str) -> axum::response::Response {
        crate::router::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .expect("请求")
    }

    // ------------------------------------------------------- A2：/threads/{id}/commands

    /// A2：正常 → 200 + `{thread_id, commands: []}`（前端 `CommandsResponse` 形状）。
    #[tokio::test]
    async fn commands_are_an_honest_empty_list() {
        let (state, principal, thread_id) = fixture().await;
        let Json(body) = list_commands(State(state), principal, Path(thread_id.to_string()))
            .await
            .expect("列表");
        assert_eq!(body["thread_id"], thread_id.to_string());
        assert_eq!(body["commands"], json!([]));
    }

    /// A2：不存在的线程 → 404（不泄露别人是否存在）。
    #[tokio::test]
    async fn commands_of_a_missing_thread_are_404() {
        let (state, principal, _) = fixture().await;
        let error = list_commands(State(state), principal, Path(ThreadId::now().to_string()))
            .await
            .expect_err("没有这条线程");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    /// A2：未授权 → 401。
    #[tokio::test]
    async fn commands_require_a_bearer() {
        let (state, _, thread_id) = fixture().await;
        let response = crate::router::router(state)
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/threads/{thread_id}/commands"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A2：别人的线程 → 404（归属过滤在 `owned_thread_id`）。
    #[tokio::test]
    async fn commands_of_someone_elses_thread_are_404() {
        let (state, principal, thread_id) = fixture().await;
        let other = Principal {
            user_id: "user-bob".to_owned(),
        };
        let error = list_commands(State(state.clone()), other, Path(thread_id.to_string()))
            .await
            .expect_err("不是 bob 的线程");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        // 对照：真正的所有者能读。
        assert!(
            list_commands(State(state), principal, Path(thread_id.to_string()))
                .await
                .is_ok()
        );
    }

    // ------------------------------------------------------- A6：/threads/{id}/share

    /// A6：未分享 → **200 + is_shared:false**（不是 404）。
    #[tokio::test]
    async fn unshared_thread_reports_not_shared() {
        let (state, principal, thread_id) = fixture().await;
        let Json(body) = get_share(State(state), principal, Path(thread_id.to_string()))
            .await
            .expect("未分享不是错误");
        assert_eq!(body["is_shared"], false);
        assert_eq!(body["share_token"], "");
        assert_eq!(body["share_url"], "");
        assert_eq!(body["permissions"]["allow_files"], false);
        assert_eq!(body["permissions"]["allow_download"], false);
    }

    /// A6：已分享 → is_shared:true；`share_url` 是页面路由 `/s/<code>`。
    #[tokio::test]
    async fn sharing_mints_a_page_url_and_reads_back() {
        let (state, principal, thread_id) = fixture().await;
        let Json(shared) = create_share(
            State(state.clone()),
            principal.clone(),
            Path(thread_id.to_string()),
            Some(Json(ThreadShareBody {
                is_shared: Some(true),
                permissions: None,
            })),
        )
        .await
        .expect("分享");

        let code = shared["share_token"].as_str().expect("token");
        assert_eq!(shared["is_shared"], true);
        assert_eq!(shared["share_url"], format!("/s/{code}"));

        // 再读一次：同一个 code（幂等）。
        let Json(status) = get_share(State(state), principal, Path(thread_id.to_string()))
            .await
            .expect("读状态");
        assert_eq!(status["is_shared"], true);
        assert_eq!(status["share_token"], code);
    }

    /// A6：撤销后 → is_shared:false，公开页立即 404；再分享复用同一个 code。
    #[tokio::test]
    async fn revoking_then_resharing_reuses_the_code() {
        let (state, principal, thread_id) = fixture().await;
        let Json(shared) = create_share(
            State(state.clone()),
            principal.clone(),
            Path(thread_id.to_string()),
            None,
        )
        .await
        .expect("老调用方不带 body 也是分享");
        let code = shared["share_token"].as_str().expect("token").to_owned();

        let Json(revoked) = create_share(
            State(state.clone()),
            principal.clone(),
            Path(thread_id.to_string()),
            Some(Json(ThreadShareBody {
                is_shared: Some(false),
                permissions: None,
            })),
        )
        .await
        .expect("撤销");
        assert_eq!(revoked["is_shared"], false);
        assert_eq!(revoked["share_token"], "");

        // 公开面：撤销后立刻 404（真相在数据库的 revoked_at，不靠缓存）。
        let public =
            crate::routes::public::shared(State(state.clone()), axum::extract::Path(code.clone()))
                .await
                .expect_err("撤销后公开页不可读");
        assert_eq!(public.status(), StatusCode::NOT_FOUND);

        // 再分享：同一个 code 恢复。
        let Json(reshared) = create_share(
            State(state),
            principal,
            Path(thread_id.to_string()),
            Some(Json(ThreadShareBody {
                is_shared: Some(true),
                permissions: None,
            })),
        )
        .await
        .expect("再分享");
        assert_eq!(reshared["is_shared"], true);
        assert_eq!(reshared["share_token"], code);
    }

    /// A6：撤销一个从没分享过的线程 → 200 + is_shared:false（幂等，不是 404）。
    #[tokio::test]
    async fn revoking_an_unshared_thread_is_idempotent() {
        let (state, principal, thread_id) = fixture().await;
        let Json(body) = create_share(
            State(state),
            principal,
            Path(thread_id.to_string()),
            Some(Json(ThreadShareBody {
                is_shared: Some(false),
                permissions: None,
            })),
        )
        .await
        .expect("本来就没分享");
        assert_eq!(body["is_shared"], false);
    }

    /// A6：未授权 → 401；不存在 / 别人的线程 → 404。
    #[tokio::test]
    async fn share_status_is_guarded() {
        let (state, _, thread_id) = fixture().await;
        let unauthenticated = crate::router::router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/threads/{thread_id}/share"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let missing = get(
            &state,
            &format!("/api/v1/threads/{}/share", ThreadId::now()),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    /// A6：走完整 HTTP 路由时形状不变（POST 读 body 的 is_shared）。
    #[tokio::test]
    async fn share_over_http_honors_the_body() {
        let (state, _, thread_id) = fixture().await;
        let response = post_json(
            &state,
            &format!("/api/v1/threads/{thread_id}/share"),
            r#"{"is_shared":true,"permissions":{"allow_files":true}}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["is_shared"], true);
        assert!(body["share_token"].as_str().is_some_and(|t| !t.is_empty()));
        // v1 不落地按链接的文件权限：请求里的 true 不会回显成已生效。
        assert_eq!(body["permissions"]["allow_files"], false);
    }
}

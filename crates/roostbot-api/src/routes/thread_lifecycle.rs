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
use roostbot_core::{ItemId, RunId, ThreadId};
use roostbot_protocol::item::ThreadSettings;
use roostbot_protocol::{Thread, TurnStatus};
use roostbot_store::{
    DeleteOutcome, ForkOutcome, NewFeedback, NewShareLink, RewindOutcome, ShareLink,
    ShareLinkPatch, StoreError, ThreadCursor, ThreadSummary, Wakeup,
};
use roostbot_tools::{CommandJob, CommandStatus};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::artifacts::generate_share_code;
use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::{ensure_home_workspace, workspace_for};
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::tier::plan_tier;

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
    // 对话分叉 / 回溯（issue #195，ADR 0033）。fork 是复制，rewind 是截断
    // （危险操作，必须显式 confirm）。
    route(Method::POST, "/api/v1/threads/{thread_id}/fork", || {
        post(fork_thread)
    }),
    route(Method::POST, "/api/v1/threads/{thread_id}/rewind", || {
        post(rewind_thread)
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
    // 后台交棒命令：列表 + 详情 + stop。数据源是 `command_jobs` 账本（交棒时
    // 写入、等待器/watcher 收口），不是斜杠命令。
    route(Method::GET, "/api/v1/threads/{thread_id}/commands", || {
        get(list_commands)
    }),
    route(
        Method::GET,
        "/api/v1/threads/{thread_id}/commands/{command_id}",
        || get(get_command),
    ),
    route(
        Method::POST,
        "/api/v1/threads/{thread_id}/commands/{command_id}/stop",
        || post(stop_command),
    ),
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
    // 前端 `Thread` 的顶层字段（apps/web/src/types/api.ts，issue #30）：
    // 协议对象把它们放在 `settings` 里，这里再补一份顶层视图；**不删**
    // `settings`，旧消费方仍然读那一份。
    let settings = &summary.thread.settings;
    value["llm_model"] = json!(settings.model);
    value["subagents_allowed"] = json!(settings.subagents_allowed);
    value["reasoning_effort"] = json!(settings.reasoning_effort);
    value["fast_mode"] = json!(settings.fast_mode);
    value["is_pinned"] = json!(summary.pinned);
    // 明确 `false`：我们没有 dsalpha 的"跨 provider 把上下文加密成只有对方能读
    // 的摘要"这一步（summary_handoff），换模型不需要前端等一个交棒回合。
    // 不写这个键会让前端在部分模型切换上等一个永远不会来的完成帧。
    value["summary_handoff"] = json!(false);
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
    /// 只列该工作区的线程；缺省 = 全部（前端侧栏按工作区分组时会带上它）。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

/// `GET /api/v1/threads?limit=&cursor=&archived=`
pub async fn list_threads(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListThreadsQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = normalize_limit(query.limit);
    let cursor = query.cursor.as_deref().map(decode_cursor).transpose()?;
    let workspace = query
        .workspace_id
        .as_deref()
        .map(|raw| {
            Uuid::parse_str(raw).map_err(|_| {
                ApiError::bad_request_with(json!({
                    "code": "invalid_workspace_id",
                    "workspace_id": raw,
                }))
            })
        })
        .transpose()?;
    // 多取一条判断还有没有下一页。
    let summaries = state
        .stores
        .thread
        .list_page(
            &principal.user_id,
            limit + 1,
            cursor,
            query.archived.unwrap_or(false),
            workspace,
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
    /// 创建时的初始模型；之后可以通过 PATCH 或带 `model` 的发送切换（issue #30）。
    #[serde(default)]
    pub model: Option<String>,
    /// **显式**绑定的 Bot（issue #61，方案 A）。
    ///
    /// 只有从 Bot 卡片 / `/chat?bot=` 这类入口新建线程时才传：它让线程第一次
    /// 发送就以该身份跑（模型 / 工具面 / 审批档）。省略 = generic roostbot，
    /// 不再落到"工作区里最新的 analyst"。
    #[serde(default)]
    pub bot_id: Option<String>,
}

/// `POST /api/v1/threads` → 201 + `Content-Location`。
///
/// `bot_id` 是**显式**绑定（issue #61）：省略时线程不带身份，后面的回合是
/// generic roostbot（工具全量）；传了则必须是当前用户自己的、属于该工作区的
/// Bot。不存在 / 别人的 → 404 `bot_not_found`，跨工作区 → 400
/// `bot_workspace_mismatch`。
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
    // 显式 Bot 入口（issue #61）：只接受当前用户自己的、属于这个工作区的 Bot。
    // 不传 = 不绑身份，不能落到地方默认。
    let bot = match body
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => {
            let bot_id = raw.parse::<Uuid>().map_err(|_| {
                ApiError::bad_request_with(json!({
                    "code": "invalid_bot_id",
                    "bot_id": raw,
                    "message": "bot_id 不是合法 UUID",
                }))
            })?;
            let bot = state
                .stores
                .bots
                .bot_for_user(&principal.user_id, bot_id)
                .await?
                .ok_or_else(|| {
                    ApiError::not_found_with(json!({
                        "code": "bot_not_found",
                        "bot_id": bot_id,
                    }))
                })?;
            if bot.workspace_id != Some(workspace.id.as_uuid()) {
                return Err(ApiError::bad_request_with(json!({
                    "code": "bot_workspace_mismatch",
                    "bot_id": bot_id,
                    "workspace_id": workspace.id,
                    "message": "这个 Bot 属于别的工作区，不能绑在这条线程上",
                })));
            }
            Some(bot)
        }
        None => None,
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
        let plan = plan_tier(&state, &principal).await;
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
                bot_id: bot
                    .as_ref()
                    .map(|bot| roostbot_core::BotId::from_uuid(bot.id)),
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
        pinned: false,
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
fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// `PATCH /api/v1/threads/{id}` 的可编辑字段（issue #30）。
///
/// **三态**：键缺失 = 不改；显式 `null` = 回到默认（`settings` 里删掉该键）；
/// 值 = 写入。`title` 的 `null` 是清空标题（与 dsalpha 一致），不是"回默认"。
///
/// 布尔字段（`archived` / `is_pinned`）没有"回默认"语义，所以用普通
/// `Option<bool>`：缺失与 `null` 都是不改。
#[derive(Debug, Default, Deserialize)]
pub struct PatchThreadBody {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub title: Option<Option<String>>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub is_pinned: Option<bool>,
    /// 线程模型。`null` = 回到目录默认；非 null 必须在模型目录里可解析。
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub llm_model: Option<Option<String>>,
    /// `llm_model` 的别名（dsalpha 的请求体叫 `llm_model`，旧前端可能叫 `model`）。
    /// 两个都给时以 `llm_model` 为准。
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub subagents_allowed: Option<Option<bool>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub reasoning_effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub fast_mode: Option<Option<bool>>,
}

impl PatchThreadBody {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.archived.is_none()
            && self.is_pinned.is_none()
            && self.llm_model.is_none()
            && self.model.is_none()
            && self.subagents_allowed.is_none()
            && self.reasoning_effort.is_none()
            && self.fast_mode.is_none()
    }
}

/// 校验 PATCH 里的模型 key：与起回合同一套目录解析（含套餐 / provider / 密钥），
/// 失败映射成 400 `model_unavailable`。返回 trim 过的 key。
async fn validated_model(
    state: &AppState,
    principal: &Principal,
    raw: &str,
) -> Result<String, ApiError> {
    let key = raw.trim();
    let plan = plan_tier(state, principal).await;
    state
        .catalog
        .resolve_for_provider(key, plan, None)
        .map_err(|err| crate::turn::model_unavailable(key, &err))?;
    Ok(key.to_owned())
}

/// `PATCH /api/v1/threads/{id}`：改标题 / 归档 / 置顶 / 模型 / 调优字段。
///
/// 只有**显式出现**的键才写；`null` 对 `settings` 里的字段表示回到默认。
/// 全空 body 是 400：一个什么都没改的 PATCH 通常是客户端 bug，静默 200 会让它
/// 更难发现（dsalpha 也回 400）。
pub async fn patch_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Json(body): Json<PatchThreadBody>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    if body.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "empty_patch",
            "message": "PATCH 至少要带一个可编辑字段",
        })));
    }

    let title = body.title.map(|title| {
        title
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    });
    // `llm_model` 优先；显式 null 也算"出现"（回默认），不能被别名盖掉。
    let model_update = if body.llm_model.is_some() {
        body.llm_model
    } else {
        body.model
    };
    let model_update = match model_update {
        Some(Some(raw)) => Some(Some(validated_model(&state, &principal, &raw).await?)),
        Some(None) => Some(None),
        None => None,
    };
    let reasoning_effort = body.reasoning_effort.map(|value| {
        value
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    });

    let summary = state
        .stores
        .thread
        .update_thread(thread_id, title, body.archived, body.is_pinned)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => thread_not_found(thread_id),
            other => other.into(),
        })?;

    let mut settings = summary.thread.settings.clone();
    if let Some(model) = model_update {
        settings.model = model;
    }
    if let Some(allowed) = body.subagents_allowed {
        settings.subagents_allowed = allowed;
    }
    if let Some(effort) = reasoning_effort {
        settings.reasoning_effort = effort;
    }
    if let Some(fast) = body.fast_mode {
        settings.fast_mode = fast;
    }
    if settings != summary.thread.settings {
        state
            .stores
            .thread
            .set_settings(thread_id, settings.clone())
            .await
            .map_err(|err| match err {
                StoreError::NotFound(_) => thread_not_found(thread_id),
                other => other.into(),
            })?;
    }
    let mut summary = summary;
    summary.thread.settings = settings;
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

// ---------------------------------------------------------------- 分叉 / 回溯

/// `POST /api/v1/threads/{id}/fork?from_item=<item_id>` 的查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct ForkQuery {
    #[serde(default)]
    pub from_item: Option<String>,
}

/// `POST /api/v1/threads/{id}/rewind?to_item=<item_id>` 的查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct RewindQuery {
    #[serde(default)]
    pub to_item: Option<String>,
}

/// rewind 的请求体：`{"confirm": true}`。
///
/// 截断不可撤销，必须有一次显式确认；缺省 = 400，不把"没传"当成同意。
#[derive(Debug, Default, Deserialize)]
pub struct RewindBody {
    #[serde(default)]
    pub confirm: bool,
}

fn parse_item_param(raw: Option<&str>, param: &str) -> Result<ItemId, ApiError> {
    let Some(raw) = raw else {
        return Err(ApiError::bad_request_with(json!({
            "code": "missing_item_id",
            "param": param,
            "message": format!("缺少 {param}（item id）"),
        })));
    };
    raw.trim().parse::<ItemId>().map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_item_id",
            "param": param,
            "value": raw,
        }))
    })
}

/// `POST /api/v1/threads/{id}/fork?from_item=<item_id>`
///
/// 201 + `Content-Location: /api/v1/threads/{new_id}`。新线程的 items 到
/// `from_item`（含）为止与源线程逐条一致；源线程一个字节都不改。
///
/// 源线程有 running run（含 park 中的父回合）→ **409 `thread_busy`**，
/// 不留下半个新线程。`from_item` 不属于源线程 → 404 `fork_item_not_found`。
pub async fn fork_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Query(query): Query<ForkQuery>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let from_item = parse_item_param(query.from_item.as_deref(), "from_item")?;

    let new_thread_id = ThreadId::now();
    let outcome = state
        .stores
        .thread
        .fork_thread(thread_id, from_item, new_thread_id)
        .await?;
    match outcome {
        ForkOutcome::Busy => Err(thread_busy(thread_id)),
        ForkOutcome::ItemNotFound => Err(ApiError::not_found_with(json!({
            "code": "fork_item_not_found",
            "thread_id": thread_id.to_string(),
            "item_id": from_item.to_string(),
        }))),
        ForkOutcome::Forked {
            thread,
            from_seq,
            item_count,
        } => {
            let summary = ThreadSummary {
                thread: *thread,
                archived: false,
                pinned: false,
            };
            let mut body = thread_json(&state, &principal, &summary).await?;
            body["forked_from_thread_id"] = json!(thread_id.to_string());
            body["forked_from_item_id"] = json!(from_item.to_string());
            body["forked_from_seq"] = json!(from_seq);
            body["item_count"] = json!(item_count);
            let mut response = (StatusCode::CREATED, Json(body)).into_response();
            response.headers_mut().insert(
                header::CONTENT_LOCATION,
                HeaderValue::from_str(&format!("/api/v1/threads/{new_thread_id}"))
                    .expect("location 是合法头值"),
            );
            Ok(response)
        }
    }
}

/// `POST /api/v1/threads/{id}/rewind?to_item=<item_id>` + `{"confirm":true}`
///
/// 200 `{thread_id, to_item_id, to_seq, removed_items}`。删除
/// `seq > to_item.seq` 的 items（审计写 `thread_rewinds`），下一回合从该点继续。
///
/// 未确认 → 400 `rewind_confirmation_required`；有 running run → 409
/// `thread_busy`（一条 item 都没动）；`to_item` 不属于线程 → 404
/// `rewind_item_not_found`。
pub async fn rewind_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Query(query): Query<RewindQuery>,
    body: Option<Json<RewindBody>>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let to_item = parse_item_param(query.to_item.as_deref(), "to_item")?;
    if !body.is_some_and(|Json(body)| body.confirm) {
        return Err(ApiError::bad_request_with(json!({
            "code": "rewind_confirmation_required",
            "thread_id": thread_id.to_string(),
            "message": "rewind 会永久删除该点之后的 items，请显式传 {\"confirm\": true}",
        })));
    }

    match state
        .stores
        .thread
        .rewind_thread(thread_id, to_item)
        .await?
    {
        RewindOutcome::Busy => Err(thread_busy(thread_id)),
        RewindOutcome::ItemNotFound => Err(ApiError::not_found_with(json!({
            "code": "rewind_item_not_found",
            "thread_id": thread_id.to_string(),
            "item_id": to_item.to_string(),
        }))),
        RewindOutcome::Rewound {
            to_seq,
            removed_items,
        } => Ok(Json(json!({
            "thread_id": thread_id.to_string(),
            "to_item_id": to_item.to_string(),
            "to_seq": to_seq,
            "removed_items": removed_items,
        }))),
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
        // 与前端 /status 合同对齐：断线/排队后 reconnect 读这两个字段。
        // `run_id` 是可重新订阅的 run；没有在飞 run 时明确为 null。
        "can_reconnect": running_run_id.is_some(),
        "run_id": running_run_id,
        "active_tasks": [],
        "item_count": thread_stats.item_count,
        "last_activity_at": thread_stats
            .last_activity_at
            .unwrap_or_else(|| thread.updated_at.clone()),
        "last_seen_item_seq": last_seen_item_seq,
    })))
}

/// `GET /api/v1/threads/{id}/commands` 的查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct CommandListQuery {
    /// 最多返回多少行；缺省 [`DEFAULT_COMMANDS_LIMIT`]，夹到 1..=[`MAX_COMMANDS_LIMIT`]。
    pub limit: Option<u32>,
}

/// 一次回多少条命令（前端托盘每 15s 轮询一次，50 条足够翻到本轮相关的行）。
const DEFAULT_COMMANDS_LIMIT: u32 = 50;
/// 上限：再大就只是把整张账本拖进响应，托盘也画不下。
const MAX_COMMANDS_LIMIT: u32 = 200;

/// `GET /api/v1/threads/{id}/commands` —— 线程的后台（交棒）命令列表。
///
/// 前端唯一的消费者是 `fetchCommands`（`ChatAgent/utils/api/threads.ts`），它读
/// `CommandsResponse = {thread_id, commands: CommandRun[]}`：托盘里那些"工具返回
/// 后仍在跑"的行。**不是斜杠命令**——斜杠命令由 `useSkills` 从 `GET /skills` 的
/// `command` 字段合成，与这里无关。
///
/// 数据源是 **`command_jobs` 账本**（交棒时写一行，等待器 / watcher 收口）：
/// 新的在前，只读，不改 `notified_at`。
///
/// ## 与前端 `CommandRun` 的字段对照（账本没有的字段怎么给）
///
/// | `CommandRun` | 来源 | 说明 |
/// |---|---|---|
/// | `command_id` | `command_jobs.id` | UUID 字符串 |
/// | `tool` | 常量 `"Bash"` | 只有 `run_command` 会写这张表；`execute_code` 走 `ptc_runs` |
/// | `description` | `command` 原文 | 账本**不存** agent 的说明；命令原文是真实的替代，托盘按它命名 |
/// | `exit_code` | `command_jobs.exit_code` | 运行中为 `null` |
/// | `tool_call_id` | **恒 `null`** | 账本不存 tool call id：托盘行不可点开工具卡（`CommandListRows` 对 null 有分支） |
/// | `log_path` | **恒 `""`** | 本部署**没有命令日志文件**，不编造路径；尾部输出在详情接口 |
/// | `started_at` | `command_jobs.started_at` | 见 [`command_run_json`] 的说明：这是交棒时刻 |
/// | `handed_off_at` | 同上 | 交棒时刻就是账本行写入时刻 |
/// | `ended_at` | `command_jobs.ended_at` | 运行中为 `null` |
/// | `status` | `done→completed` / `killed→stopped` / `failed→failed` / `running→running` | 见 [`command_state`] |
/// | `failure_reason` | 推导 | `failed` 且有退出码 → `exit`；没有退出码 → `lost` |
/// | `stopping` | 不返回 | 本部署没有可用的 stop（见 [`stop_command`]） |
pub async fn list_commands(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Query(query): Query<CommandListQuery>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let limit = query
        .limit
        .unwrap_or(DEFAULT_COMMANDS_LIMIT)
        .clamp(1, MAX_COMMANDS_LIMIT);
    let jobs = list_command_jobs(&state, thread_id, limit).await?;
    Ok(Json(json!({
        "thread_id": thread_id.to_string(),
        "commands": jobs.iter().map(command_run_json).collect::<Vec<_>>(),
    })))
}

/// `GET /api/v1/threads/{id}/commands/{command_id}` —— 单条命令的详情。
///
/// 列表已经给了状态与时间；这里补的是**托盘展开要看的输出**：账本里的
/// `stdout_tail` / `stderr_tail`（各最多 8 KiB，见 `roostbot_tools::TAIL_LIMIT`）。
/// 形状是列表行（`CommandRun`）**加上** `thread_id` 与两条尾部输出，不放信封。
pub async fn get_command(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_thread, raw_command)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let command_id = parse_command_id(&raw_command)?;
    let job = find_command_job(&state, thread_id, command_id).await?;
    let mut detail = command_run_json(&job);
    detail["thread_id"] = json!(thread_id.to_string());
    detail["stdout_tail"] = json!(job.stdout_tail);
    detail["stderr_tail"] = json!(job.stderr_tail);
    Ok(Json(detail))
}

/// `POST /api/v1/threads/{id}/commands/{command_id}/stop` —— **诚实的不支持**。
///
/// 交棒之后的命令不在本进程里：执行 future 在独立任务里，容器 / 宿主机上的
/// 进程由 provider 持有；`roostbot-exec` 的 `ExecServer` 只有"发起 + 等结果"，
/// **没有 kill / cancel 的 API**。控制面既没有进程句柄，也没有 provider 的终止
/// 通道，所以这里给 **501 `command_stop_unsupported`**，而不是回一个假的
/// `{stopped:true}` 让前端把行画成"已停止"。
///
/// 已经结束的命令再停是 **409 `command_already_ended`**（它已经没有了可停止的
/// 对象）；不存在 / 不属于这个线程的 id 是 404。
///
/// 默认的 300s 等待上限到点只是**交棒**，命令继续跑——这也是为什么托盘里会出现
/// 仍可运行的行、而这里停不掉它。
pub async fn stop_command(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_thread, raw_command)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let thread_id = parse_thread_id(&raw_thread)?;
    owned_thread_id(&state, &principal, &thread_id).await?;
    let command_id = parse_command_id(&raw_command)?;
    let job = find_command_job(&state, thread_id, command_id).await?;
    if job.status != CommandStatus::Running {
        return Err(ApiError::conflict_with(json!({
            "code": "command_already_ended",
            "message": "这条命令已经结束，没有可停止的对象",
            "thread_id": thread_id.to_string(),
            "command_id": job.id.to_string(),
            "status": command_state(&job).0,
        })));
    }
    Err(ApiError::not_implemented_with(json!({
        "code": "command_stop_unsupported",
        "message": "本部署没有命令终止通道（命令已交棒到独立进程，执行面不提供 kill API），请等它自己结束",
        "thread_id": thread_id.to_string(),
        "command_id": job.id.to_string(),
        "status": "running",
    })))
}

/// 账本读取失败 → 500（存储故障不是"这个线程没有命令"）。
fn command_ledger_error(err: &roostbot_agent::tool::ToolError) -> ApiError {
    ApiError::Internal(format!("command_jobs 读取失败: {err}"))
}

/// 线程的命令行；没有账本（无库部署）就是空列表。
async fn list_command_jobs(
    state: &AppState,
    thread_id: ThreadId,
    limit: u32,
) -> Result<Vec<CommandJob>, ApiError> {
    let Some(store) = state.command_jobs.as_deref() else {
        return Ok(Vec::new());
    };
    store
        .list_by_thread(thread_id, usize::try_from(limit).unwrap_or(usize::MAX))
        .await
        .map_err(|err| command_ledger_error(&err))
}

/// 线程内的一条命令；不存在（或不属于这个线程）→ 404。
async fn find_command_job(
    state: &AppState,
    thread_id: ThreadId,
    command_id: uuid::Uuid,
) -> Result<CommandJob, ApiError> {
    let Some(store) = state.command_jobs.as_deref() else {
        return Err(command_not_found(thread_id, command_id));
    };
    store
        .find_in_thread(thread_id, command_id)
        .await
        .map_err(|err| command_ledger_error(&err))?
        .ok_or_else(|| command_not_found(thread_id, command_id))
}

fn command_not_found(thread_id: ThreadId, command_id: uuid::Uuid) -> ApiError {
    ApiError::not_found_with(json!({
        "code": "command_not_found",
        "message": "这个线程里没有这条命令",
        "thread_id": thread_id.to_string(),
        "command_id": command_id.to_string(),
    }))
}

fn parse_command_id(raw: &str) -> Result<uuid::Uuid, ApiError> {
    raw.parse::<uuid::Uuid>().map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_command_id",
            "message": "command_id 不是合法 UUID",
        }))
    })
}

/// 账本状态 → 前端 `CommandRun` 的 `status` 与 `failure_reason`。
///
/// `done` 是"进程退出码 0"，对应前端的 `completed`；`killed`（provider 终止 /
/// 未来的 stop）对应 `stopped`；`failed` 按有没有退出码区分：有退出码是命令自己
/// 失败（`exit`），没有退出码是它随着电脑失联（`lost`）。
fn command_state(job: &CommandJob) -> (&'static str, Option<&'static str>) {
    match job.status {
        CommandStatus::Running => ("running", None),
        CommandStatus::Done => ("completed", None),
        CommandStatus::Killed => ("stopped", None),
        CommandStatus::Failed => (
            "failed",
            Some(if job.exit_code.is_some() {
                "exit"
            } else {
                "lost"
            }),
        ),
    }
}

/// 一行账本 → `CommandRun`（前端 `apps/web/src/types/commands.ts`）。
///
/// **时间语义**：账本只在**交棒**时写行，命令真正的开始时刻（工具等它的那
/// `wait_secs`）没有落库。所以 `started_at = handed_off_at = 账本 started_at`，
/// 托盘里的"已运行 N 分钟"会比真实运行时间短一段等待期；不拿 `- wait_secs`
/// 反推（那会假装每个命令都恰好等满上限）。
///
/// `tool_call_id` 与 `log_path` 没有真实来源：前者给 `null`（托盘行不可点开
/// 工具卡），后者给空串（本部署没有 `.agents/.../commands/*.log` 这类文件）。
/// 缺的字段不编：尾部输出改由详情接口回。
fn command_run_json(job: &CommandJob) -> Value {
    let (status, failure_reason) = command_state(job);
    json!({
        "command_id": job.id.to_string(),
        "tool": "Bash",
        "description": job.command,
        // 账本没有 agent 的说明；这里多给一份命令原文，前端可直显。
        "command": job.command,
        "status": status,
        "exit_code": job.exit_code,
        "failure_reason": failure_reason,
        "tool_call_id": Value::Null,
        "log_path": "",
        "started_at": format_instant(job.started_at),
        "handed_off_at": format_instant(job.started_at),
        "ended_at": job.ended_at.map(format_instant),
    })
}

fn format_instant(time: chrono::DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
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
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use roostbot_tools::{
        CommandJobStore, CommandOutcome, CommandStatus, MemoryCommandJobStore, NewCommandJob,
    };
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
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    async fn fixture() -> (AppState, Principal, ThreadId) {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal::new(USER);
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

    /// 同 [`fixture`]，但接上内存交棒账本（`command_jobs` 的测试实现）。
    async fn fixture_with_jobs() -> (AppState, Principal, ThreadId, Arc<MemoryCommandJobStore>) {
        let jobs = Arc::new(MemoryCommandJobStore::new());
        let state = AppState::builder(settings(), None)
            .with_command_jobs(Arc::clone(&jobs) as Arc<dyn CommandJobStore>)
            .build();
        let principal = Principal::new(USER);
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
                    title: Some("命令测试".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                &principal.user_id,
            )
            .await
            .expect("建线程");
        (state, principal, thread_id, jobs)
    }

    /// 往账本里交棒一行，返回 job id。
    async fn start_job(
        jobs: &MemoryCommandJobStore,
        thread_id: ThreadId,
        command: &str,
    ) -> uuid::Uuid {
        let id = Uuid::now_v7();
        jobs.start(NewCommandJob {
            id,
            thread_id,
            run_id: RunId::now(),
            turn_id: Some(roostbot_core::TurnId::now()),
            command: command.to_owned(),
            wait_secs: 300,
        })
        .await
        .expect("交棒");
        id
    }

    async fn finish_job(
        jobs: &MemoryCommandJobStore,
        id: uuid::Uuid,
        status: CommandStatus,
        exit_code: Option<i32>,
        stdout_tail: &str,
        stderr_tail: &str,
    ) {
        jobs.finish(
            id,
            CommandOutcome {
                status,
                exit_code,
                stdout_tail: stdout_tail.to_owned(),
                stderr_tail: stderr_tail.to_owned(),
            },
        )
        .await
        .expect("收口");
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

    /// A2：没有账本（无库部署）→ 200 + 空数组，而不是 404。
    #[tokio::test]
    async fn commands_without_a_ledger_are_an_honest_empty_list() {
        let (state, principal, thread_id) = fixture().await;
        let Json(body) = list_commands(
            State(state),
            principal,
            Path(thread_id.to_string()),
            Query(CommandListQuery::default()),
        )
        .await
        .expect("列表");
        assert_eq!(body["thread_id"], thread_id.to_string());
        assert_eq!(body["commands"], json!([]));
    }

    /// A2：账本里的三种状态（running / done / killed）→ 新的在前，形状对齐
    /// 前端 `CommandRun`（`apps/web/src/types/commands.ts`）。
    #[tokio::test]
    async fn commands_list_the_ledger_newest_first_in_the_frontend_shape() {
        let (state, principal, thread_id, jobs) = fixture_with_jobs().await;
        let done = start_job(&jobs, thread_id, "make build").await;
        let killed = start_job(&jobs, thread_id, "npm run watch").await;
        let running = start_job(&jobs, thread_id, "pytest -q").await;
        finish_job(&jobs, done, CommandStatus::Done, Some(0), "built\n", "").await;
        finish_job(&jobs, killed, CommandStatus::Killed, None, "", "").await;

        let Json(body) = list_commands(
            State(state.clone()),
            principal.clone(),
            Path(thread_id.to_string()),
            Query(CommandListQuery::default()),
        )
        .await
        .expect("列表");

        let rows = body["commands"].as_array().expect("commands 是数组");
        assert_eq!(rows.len(), 3);
        let ids: Vec<&str> = rows
            .iter()
            .map(|row| row["command_id"].as_str().expect("command_id"))
            .collect();
        assert_eq!(
            ids,
            vec![running.to_string(), killed.to_string(), done.to_string()],
            "新的在前（交棒时刻倒序）"
        );

        // 运行中：没有结束时间、没有退出码、没有失败原因。
        let live = &rows[0];
        assert_eq!(live["status"], "running");
        assert!(live["ended_at"].is_null());
        assert!(live["exit_code"].is_null());
        assert!(live["failure_reason"].is_null());
        assert_eq!(live["description"], "pytest -q");
        assert_eq!(live["command"], "pytest -q");
        assert_eq!(live["tool"], "Bash");
        assert!(
            live["tool_call_id"].is_null(),
            "账本没有 tool call id：不许编"
        );
        assert_eq!(live["log_path"], "", "本部署没有命令日志文件：不给假路径");
        assert_eq!(
            live["started_at"], live["handed_off_at"],
            "账本只记交棒时刻"
        );
        chrono::DateTime::parse_from_rfc3339(live["started_at"].as_str().expect("started_at"))
            .expect("时间是 RFC 3339");

        // 被 kill：前端读作 stopped。
        assert_eq!(rows[1]["status"], "stopped");
        assert!(rows[1]["ended_at"].is_string());
        assert!(rows[1]["failure_reason"].is_null());

        // done：前端读作 completed，退出码原样。
        assert_eq!(rows[2]["status"], "completed");
        assert_eq!(rows[2]["exit_code"], 0);
        assert!(rows[2]["ended_at"].is_string());

        // limit：只取最新的 2 条。
        let Json(body) = list_commands(
            State(state),
            principal,
            Path(thread_id.to_string()),
            Query(CommandListQuery { limit: Some(2) }),
        )
        .await
        .expect("带 limit 的列表");
        assert_eq!(body["commands"].as_array().expect("commands").len(), 2);
    }

    /// A2：详情 → 账本里的 stdout/stderr 尾部与退出码（托盘展开看这个）。
    #[tokio::test]
    async fn command_detail_returns_the_tails_and_exit_code() {
        let (state, principal, thread_id, jobs) = fixture_with_jobs().await;
        let id = start_job(&jobs, thread_id, "cargo test").await;
        finish_job(
            &jobs,
            id,
            CommandStatus::Failed,
            Some(101),
            "test failed\n",
            "error[E0308]\n",
        )
        .await;

        let Json(body) = get_command(
            State(state),
            principal,
            Path((thread_id.to_string(), id.to_string())),
        )
        .await
        .expect("详情");

        assert_eq!(body["thread_id"], thread_id.to_string());
        assert_eq!(body["command_id"], id.to_string());
        assert_eq!(body["status"], "failed");
        assert_eq!(body["failure_reason"], "exit");
        assert_eq!(body["exit_code"], 101);
        assert_eq!(body["stdout_tail"], "test failed\n");
        assert_eq!(body["stderr_tail"], "error[E0308]\n");
        assert_eq!(body["log_path"], "");
    }

    /// A2：失败但**没有**退出码（电脑失联）→ `failure_reason=lost`，不猜 `exit`。
    #[tokio::test]
    async fn failed_without_an_exit_code_reads_as_lost() {
        let (state, principal, thread_id, jobs) = fixture_with_jobs().await;
        let id = start_job(&jobs, thread_id, "long-task").await;
        finish_job(
            &jobs,
            id,
            CommandStatus::Failed,
            None,
            "",
            "provider hung up\n",
        )
        .await;

        let Json(body) = get_command(
            State(state),
            principal,
            Path((thread_id.to_string(), id.to_string())),
        )
        .await
        .expect("详情");
        assert_eq!(body["status"], "failed");
        assert_eq!(body["failure_reason"], "lost");
        assert!(body["exit_code"].is_null());
    }

    /// 详情：未知命令 / 别的线程的命令 → 404；非法 id → 400。
    #[tokio::test]
    async fn command_detail_is_404_for_unknown_commands() {
        let (state, principal, thread_id, jobs) = fixture_with_jobs().await;
        let unknown = Uuid::now_v7();
        let error = get_command(
            State(state.clone()),
            principal.clone(),
            Path((thread_id.to_string(), unknown.to_string())),
        )
        .await
        .expect_err("没有这条命令");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        assert_eq!(error.detail_json()["code"], "command_not_found");

        // 命令属于别的线程：同样 404（不泄露存在性）。
        let foreign = start_job(&jobs, ThreadId::now(), "echo hi").await;
        let error = get_command(
            State(state.clone()),
            principal.clone(),
            Path((thread_id.to_string(), foreign.to_string())),
        )
        .await
        .expect_err("不是这个线程的命令");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);

        // 非 UUID 的 id 是参数错误，不是"没找到"。
        let error = get_command(
            State(state),
            principal,
            Path((thread_id.to_string(), "not-a-uuid".to_owned())),
        )
        .await
        .expect_err("非法 id");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.detail_json()["code"], "invalid_command_id");
    }

    /// A2：stop **没有 kill 通道** → 501 `command_stop_unsupported`，不假装 killed。
    #[tokio::test]
    async fn stop_is_an_honest_501_and_leaves_the_row_running() {
        let (state, principal, thread_id, jobs) = fixture_with_jobs().await;
        let id = start_job(&jobs, thread_id, "npm run dev").await;

        let error = stop_command(
            State(state),
            principal,
            Path((thread_id.to_string(), id.to_string())),
        )
        .await
        .expect_err("没有 kill 通道");
        assert_eq!(error.status(), StatusCode::NOT_IMPLEMENTED);
        let detail = error.detail_json();
        assert_eq!(detail["code"], "command_stop_unsupported");
        assert_eq!(detail["status"], "running");
        assert!(
            detail["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
        // 账本没被改：还是 running（没有"假装停止"）。
        assert_eq!(jobs.get(id).expect("行还在").status, CommandStatus::Running);
    }

    /// 已结束的命令再停 → 409 `command_already_ended`（没有可停止的对象）。
    #[tokio::test]
    async fn stopping_an_ended_command_is_a_conflict() {
        let (state, principal, thread_id, jobs) = fixture_with_jobs().await;
        let id = start_job(&jobs, thread_id, "true").await;
        finish_job(&jobs, id, CommandStatus::Done, Some(0), "", "").await;

        let error = stop_command(
            State(state),
            principal,
            Path((thread_id.to_string(), id.to_string())),
        )
        .await
        .expect_err("已经结束");
        assert_eq!(error.status(), StatusCode::CONFLICT);
        assert_eq!(error.detail_json()["code"], "command_already_ended");
    }

    /// stop 经完整路由也是 501（注册没漏、状态码没被别处改写）。
    #[tokio::test]
    async fn stop_over_http_is_501() {
        let (state, _, thread_id, jobs) = fixture_with_jobs().await;
        let id = start_job(&jobs, thread_id, "sleep 1").await;
        let response = crate::router::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/threads/{thread_id}/commands/{id}/stop"))
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = body_json(response).await;
        assert_eq!(body["detail"]["code"], "command_stop_unsupported");
    }

    /// A2：不存在的线程 → 404（不泄露别人是否存在）。
    #[tokio::test]
    async fn commands_of_a_missing_thread_are_404() {
        let (state, principal, _) = fixture().await;
        let error = list_commands(
            State(state),
            principal,
            Path(ThreadId::now().to_string()),
            Query(CommandListQuery::default()),
        )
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
        let other = Principal::new("user-bob");
        let error = list_commands(
            State(state.clone()),
            other,
            Path(thread_id.to_string()),
            Query(CommandListQuery::default()),
        )
        .await
        .expect_err("不是 bob 的线程");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        // 对照：真正的所有者能读。
        assert!(
            list_commands(
                State(state),
                principal,
                Path(thread_id.to_string()),
                Query(CommandListQuery::default()),
            )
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

    // ------------------------------------------------------- issue #30：可编辑字段

    const TUNING_CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"}
      },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]},
        {"key":"reasoner","display_name":"Reasoner","provider":"local","model_id":"reasoner",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":["high"]}
      ]
    }
    "#;

    fn state_with_catalog() -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(Arc::new(
                crate::catalog::ModelCatalog::from_json(TUNING_CATALOG).expect("测试目录合法"),
            ))
            .build()
    }

    async fn fixture_with_catalog() -> (AppState, Principal, ThreadId) {
        let state = state_with_catalog();
        let principal = Principal::new(USER);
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
                    title: Some("原标题".to_owned()),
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

    async fn patch_json(state: &AppState, uri: &str, body: &str) -> axum::response::Response {
        crate::router::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(uri)
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .expect("请求")
    }

    async fn stored_settings(state: &AppState, thread_id: ThreadId) -> ThreadSettings {
        state
            .stores
            .thread
            .load(thread_id)
            .await
            .expect("读线程")
            .thread
            .expect("线程存在")
            .settings
    }

    #[tokio::test]
    async fn patch_only_llm_model_changes_only_the_model() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let response = patch_json(
            &state,
            &format!("/api/v1/threads/{thread_id}"),
            r#"{"llm_model":"reasoner"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["llm_model"], "reasoner");
        assert_eq!(body["settings"]["model"], "reasoner");
        assert_eq!(body["title"], "原标题", "没出现的键不能改");
        assert_eq!(body["archived"], false);
        assert_eq!(body["is_pinned"], false);
        assert_eq!(
            stored_settings(&state, thread_id).await.model.as_deref(),
            Some("reasoner")
        );
    }

    #[tokio::test]
    async fn patch_only_title_keeps_the_model() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let first = patch_json(
            &state,
            &format!("/api/v1/threads/{thread_id}"),
            r#"{"llm_model":"reasoner"}"#,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);

        let response = patch_json(
            &state,
            &format!("/api/v1/threads/{thread_id}"),
            r#"{"title":"新标题"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["title"], "新标题");
        assert_eq!(body["llm_model"], "reasoner", "只改标题不能动模型");
        assert_eq!(body["settings"]["model"], "reasoner");
    }

    #[tokio::test]
    async fn patch_null_llm_model_returns_to_default() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let uri = format!("/api/v1/threads/{thread_id}");
        assert_eq!(
            patch_json(&state, &uri, r#"{"llm_model":"reasoner"}"#)
                .await
                .status(),
            StatusCode::OK
        );

        let response = patch_json(&state, &uri, r#"{"llm_model":null}"#).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["llm_model"], Value::Null);
        assert!(
            body["settings"].get("model").is_none(),
            "null = 从 settings 里删掉该键: {body}"
        );
        assert_eq!(
            stored_settings(&state, thread_id).await.model,
            None,
            "存储里也回到默认"
        );
    }

    #[tokio::test]
    async fn patch_unknown_model_is_400_model_unavailable() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let response = patch_json(
            &state,
            &format!("/api/v1/threads/{thread_id}"),
            r#"{"llm_model":"nope"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_json(response).await;
        assert_eq!(body["detail"]["code"], "model_unavailable");
        assert_eq!(body["detail"]["model"], "nope");
        assert_eq!(
            stored_settings(&state, thread_id).await.model,
            None,
            "被拒的 PATCH 不留写入"
        );
    }

    #[tokio::test]
    async fn patch_empty_body_is_400() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let response = patch_json(&state, &format!("/api/v1/threads/{thread_id}"), "{}").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["detail"]["code"], "empty_patch");
    }

    #[tokio::test]
    async fn patch_accepts_model_as_an_alias() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let uri = format!("/api/v1/threads/{thread_id}");
        let response = patch_json(&state, &uri, r#"{"model":"reasoner"}"#).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["llm_model"], "reasoner");

        // 两个都给时 `llm_model` 优先（别名的值是误导）。
        let response = patch_json(&state, &uri, r#"{"llm_model":"echo","model":"reasoner"}"#).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["llm_model"], "echo");
    }

    #[tokio::test]
    async fn patch_tuning_fields_roundtrip_and_null_clears_them() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let uri = format!("/api/v1/threads/{thread_id}");
        let response = patch_json(
            &state,
            &uri,
            r#"{"subagents_allowed":true,"reasoning_effort":"high","fast_mode":false}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["subagents_allowed"], true);
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["fast_mode"], false);
        assert_eq!(body["settings"]["subagents_allowed"], true);
        assert_eq!(body["settings"]["reasoning_effort"], "high");
        assert_eq!(body["settings"]["fast_mode"], false);

        let response = patch_json(
            &state,
            &uri,
            r#"{"subagents_allowed":null,"reasoning_effort":null,"fast_mode":null}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["subagents_allowed"], Value::Null);
        assert_eq!(body["reasoning_effort"], Value::Null);
        assert_eq!(body["fast_mode"], Value::Null);
        let stored = stored_settings(&state, thread_id).await;
        assert_eq!(stored.subagents_allowed, None);
        assert_eq!(stored.reasoning_effort, None);
        assert_eq!(stored.fast_mode, None);
    }

    #[tokio::test]
    async fn patch_is_pinned_roundtrips_through_the_list() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let uri = format!("/api/v1/threads/{thread_id}");
        let response = patch_json(&state, &uri, r#"{"is_pinned":true}"#).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["is_pinned"], true);

        let list = get(&state, "/api/v1/threads").await;
        assert_eq!(list.status(), StatusCode::OK);
        let body = body_json(list).await;
        let row = body["threads"]
            .as_array()
            .expect("threads 是数组")
            .iter()
            .find(|row| row["thread_id"] == thread_id.to_string())
            .expect("列表里应有这条线程");
        assert_eq!(row["is_pinned"], true);
        assert_eq!(row["llm_model"], Value::Null);

        let response = patch_json(&state, &uri, r#"{"is_pinned":false}"#).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["is_pinned"], false);
    }

    #[tokio::test]
    async fn thread_json_exposes_the_frontend_top_level_fields() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let response = get(&state, "/api/v1/threads").await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let row = body["threads"]
            .as_array()
            .expect("threads 是数组")
            .iter()
            .find(|row| row["thread_id"] == thread_id.to_string())
            .expect("列表里应有这条线程");
        assert_eq!(row["llm_model"], Value::Null, "没有模型时显式 null");
        assert_eq!(row["subagents_allowed"], Value::Null);
        assert_eq!(row["reasoning_effort"], Value::Null);
        assert_eq!(row["fast_mode"], Value::Null);
        assert_eq!(row["is_pinned"], false);
        assert_eq!(row["summary_handoff"], false);
        assert!(row["settings"].is_object(), "旧消费方仍读 settings");
        assert_eq!(row["id"], thread_id.to_string());
    }

    #[tokio::test]
    async fn thread_detail_exposes_the_same_top_level_fields() {
        let (state, _, thread_id) = fixture_with_catalog().await;
        let uri = format!("/api/v1/threads/{thread_id}");
        assert_eq!(
            patch_json(
                &state,
                &uri,
                r#"{"llm_model":"reasoner","reasoning_effort":"high"}"#
            )
            .await
            .status(),
            StatusCode::OK
        );
        let response = get(&state, &uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["llm_model"], "reasoner");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["is_pinned"], false);
        assert_eq!(body["summary_handoff"], false);
        assert_eq!(body["thread"]["settings"]["model"], "reasoner");
    }
}

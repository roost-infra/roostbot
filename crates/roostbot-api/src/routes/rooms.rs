//! 房间：一组成员 bot 共享一条有序日志（批次 6，契约 9 条）。
//!
//! - `GET/POST /api/v1/rooms`、`GET/PATCH /api/v1/rooms/{room_id}`；
//! - `GET /api/v1/rooms/{room_id}/log`（按 seq 增量读）；
//! - `POST/DELETE /api/v1/rooms/{room_id}/members[/{bot_id}]`；
//! - `POST /api/v1/rooms/{room_id}/messages`（起一轮，202）；
//! - `GET /api/v1/rooms/{room_id}/stream`（SSE，复用 RunHub 的 thread 帧）。
//!
//! **房间消息走既有 thread/turn/item 协议**：每个房间一条 `thread_id`，消息是这条
//! 线程的 turn；`GET …/log` 只是把 items 投影成带 sender 的日志行，不另存正文。
//!
//! 访问：owner 本人，或拥有房间里任一活 bot；非成员 **403**（房间是共享资源，
//! 与工作区"非 owner 404"的语义不同）。不存在的房间仍是 404。

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use roostbot_core::{RunId, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{Item, ItemKind, ThreadSettings};
use roostbot_protocol::{Notification, Thread, Turn, TurnStatus, frame_id};
use roostbot_store::{Bot, Room, RoomRound};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::auth::Principal;
use crate::catalog::CatalogError;
use crate::conversation::{RunStart, home_workspace, load_history, persist_turn_start, spawn_run};
use crate::error::ApiError;
use crate::error::bot::BotError;
use crate::frame_bus::FrameSubscription;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::tier::plan_tier;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/rooms", || get(list_rooms)),
    route(Method::POST, "/api/v1/rooms", || post(create_room)),
    route(Method::GET, "/api/v1/rooms/{room_id}", || get(get_room)),
    route(Method::PATCH, "/api/v1/rooms/{room_id}", || {
        patch(update_room)
    }),
    route(Method::GET, "/api/v1/rooms/{room_id}/log", || {
        get(get_room_log)
    }),
    route(Method::POST, "/api/v1/rooms/{room_id}/members", || {
        post(add_member)
    }),
    route(
        Method::DELETE,
        "/api/v1/rooms/{room_id}/members/{bot_id}",
        || delete(remove_member),
    ),
    route(Method::POST, "/api/v1/rooms/{room_id}/messages", || {
        post(post_message)
    }),
    route(Method::GET, "/api/v1/rooms/{room_id}/stream", || {
        get(stream_room)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 每个房间的成员上限（`GET /rooms` 的 `max_bots`，沿用前端字段名）。
pub const MAX_MEMBERS_PER_ROOM: usize = 20;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const DEFAULT_LOG_LIMIT: usize = 100;
const MAX_NAME_CHARS: usize = 120;

fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, BotError> {
    Uuid::parse_str(raw).map_err(|_| {
        BotError::bad_request(json!({ "code": "invalid_uuid", "field": field, "value": raw }))
    })
}

fn normalize_name(raw: &str) -> Result<String, BotError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(BotError::bad_request(json!({
            "code": "invalid_name",
            "max_chars": MAX_NAME_CHARS,
        })));
    }
    Ok(name.to_owned())
}

// ------------------------------------------------------------------ 视图

#[derive(Debug, Clone, Serialize)]
pub struct RoomMemberView {
    pub bot_id: Uuid,
    pub name: String,
    pub role: String,
    pub status: &'static str,
    /// 房间内角色（host/member）。v1 的 `room_members` 没有这一列，
    /// 主持人也恒 null → 没有来源，给 null（前端的类型允许缺失/可空）。
    pub room_role: Option<&'static str>,
    /// bot 的头像元数据（`bots.avatar`，形状由前端决定）。
    /// 空对象 / null = 没配头像 → null。
    pub avatar: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomView {
    pub room_id: Uuid,
    pub owner_id: String,
    pub name: String,
    pub thread_id: ThreadId,
    pub created_at: String,
    pub updated_at: String,
    pub members: Vec<RoomMemberView>,
    // ---------------------------------------------------------------- P2.1
    /// 房间公告。v1 的 `rooms` 表没有这一列（只有 id/owner_id/name/thread_id），
    /// 也没有写它的接口 → 空串（前端读空串 = "没有公告"），不回显编造内容。
    pub bulletin: String,
    /// 主持人 bot。v1 没有"主持人"这个角色（`room_members` 没有 role 列；
    /// 每轮由请求里指定的 bot 或第一个成员回答）→ `null`。
    pub host_bot_id: Option<Uuid>,
    /// 谁回答一轮（前端 `RoomResponder`: everyone|mentions|member:<id>）。
    /// v1 的 `rooms` 没有这一列，`POST /rooms` 也忽略 `responder`
    /// → 没有来源，给 `null`（不冒充 "everyone"）。
    pub responder: Option<&'static str>,
    /// 最高日志 seq，与 `GET /rooms/{id}/log` 的 `latest_seq` 同口径。
    pub latest_seq: u64,
    /// 最新一条消息的预览（截断到 [`PREVIEW_CHARS`] 个字符）；没有消息 → `null`。
    pub preview: Option<String>,
    /// 最新一轮的 id（最新一条消息所属的 turn）。
    pub round_id: Option<TurnId>,
    /// 最新一轮的状态，前端词表 `queued|running|failed|finished`。
    ///
    /// v1 只分得出两种：有在跑的 run → `"running"`；否则有轮次 → `"finished"`。
    /// **失败/取消不单独报**：`room_rounds` 不存结果，`load_tail` 也不带 turns，
    /// 现算要读整条线程或多一次查询——按 `finished`（"这一轮结束了"）报。
    pub round_status: Option<&'static str>,
    /// 房间的会话线程挂在哪个工作区（线程行的 `workspace_id`）。
    pub workspace_id: Option<WorkspaceId>,
    /// 房间状态。v1 没有归档功能 → 恒 `"active"`（前端词表 active/archived）。
    pub status: &'static str,
}

/// 列表预览的截断长度（**字符**，不是字节：中文一条消息就 3 字节/字）。
const PREVIEW_CHARS: usize = 200;
/// 取"最新一条消息"的投影窗口大小。
///
/// 房间列表按房间数放大，**不能**用 `load`（长线程会读满 5000 条）：这里只要
/// 最后几条就够算 `latest_seq` / `preview` / `round_id`。
const PREVIEW_WINDOW: usize = 5;

/// 房间列表/详情要算的那几个派生字段（一次 `load_tail` + 一次 `running_run`）。
struct RoomFacts {
    latest_seq: u64,
    preview: Option<String>,
    round_id: Option<TurnId>,
    round_status: Option<&'static str>,
    workspace_id: Option<WorkspaceId>,
}

async fn room_facts(state: &AppState, room: &Room) -> Result<RoomFacts, BotError> {
    let stored = state
        .stores
        .thread
        .load_tail(room.thread_id, PREVIEW_WINDOW)
        .await?;
    let latest_seq = stored
        .items
        .iter()
        .filter_map(|item| item.seq)
        .max()
        .unwrap_or(0);
    // 会话级 system 是模型上下文事实，不是房间消息：预览与轮次都跳过它。
    let newest = stored
        .items
        .iter()
        .filter(|item| !matches!(item.kind, ItemKind::SystemMessage { .. }))
        .max_by_key(|item| item.seq.unwrap_or(0));
    let preview = newest.map(|item| truncate_chars(&item_content(item), PREVIEW_CHARS));
    let round_id = newest.map(|item| item.turn_id);
    let running = state.stores.thread.running_run(room.thread_id).await?;
    let round_status = if running.is_some() {
        Some("running")
    } else if round_id.is_some() {
        Some("finished")
    } else {
        None
    };
    Ok(RoomFacts {
        latest_seq,
        preview,
        round_id,
        round_status,
        workspace_id: stored.thread.as_ref().map(|thread| thread.workspace_id),
    })
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max).collect()
}

async fn member_views(state: &AppState, room_id: Uuid) -> Result<Vec<RoomMemberView>, BotError> {
    let ids = state.stores.bots.room_members(room_id).await?;
    let mut views = Vec::with_capacity(ids.len());
    for bot_id in ids {
        // 软删的 bot 不再出现（成员行保留，视图跳过）。
        if let Some(bot) = state.stores.bots.get_bot(bot_id).await? {
            let avatar = if bot.avatar.is_null()
                || bot
                    .avatar
                    .as_object()
                    .is_some_and(serde_json::Map::is_empty)
            {
                serde_json::Value::Null
            } else {
                bot.avatar.clone()
            };
            views.push(RoomMemberView {
                bot_id: bot.id,
                name: bot.name,
                role: bot.role,
                status: "active",
                room_role: None,
                avatar,
            });
        }
    }
    Ok(views)
}

async fn room_view(state: &AppState, room: &Room) -> Result<RoomView, BotError> {
    let facts = room_facts(state, room).await?;
    Ok(RoomView {
        room_id: room.id,
        owner_id: room.owner_id.clone(),
        name: room.name.clone(),
        thread_id: room.thread_id,
        created_at: room.created_at.clone(),
        updated_at: room.updated_at.clone(),
        members: member_views(state, room.id).await?,
        bulletin: String::new(),
        host_bot_id: None,
        responder: None,
        latest_seq: facts.latest_seq,
        preview: facts.preview,
        round_id: facts.round_id,
        round_status: facts.round_status,
        workspace_id: facts.workspace_id,
        status: "active",
    })
}

// ------------------------------------------------------------------ 请求体

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// 前端按工作区过滤；v1 的房间没有 workspace 列，接受但忽略。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateRoomBody {
    pub name: String,
    #[serde(default)]
    pub member_bot_ids: Vec<String>,
    /// 前端会带 workspace_id；v1 接受但忽略。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateRoomBody {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AddMemberBody {
    pub bot_id: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct SendMessageBody {
    #[serde(default)]
    pub content: String,
    /// 回答这一轮的成员 bot；省略 = 第一个成员。
    #[serde(default)]
    pub bot_id: Option<String>,
    /// 覆盖 bot 的默认模型；省略 = bot.model / 目录默认。
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub since_seq: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct StreamQuery {
    #[serde(default)]
    pub run_id: Option<String>,
    /// 帧游标：`?last_seq=`（前端）或 `?after=`（与 threads 一致）。
    #[serde(default)]
    pub last_seq: Option<u64>,
    #[serde(default)]
    pub after: Option<u64>,
}

// ------------------------------------------------------------------ 助手

async fn load_room_by_id(state: &AppState, room_id: Uuid) -> Result<Room, BotError> {
    state
        .stores
        .bots
        .get_room(room_id)
        .await?
        .ok_or_else(BotError::room_not_found)
}

/// 成员（owner 或拥有成员 bot）才能访问。
async fn accessible_room(
    state: &AppState,
    principal: &Principal,
    raw_id: &str,
) -> Result<Room, BotError> {
    let room_id = parse_uuid(raw_id, "room_id")?;
    let room = load_room_by_id(state, room_id).await?;
    if state
        .stores
        .bots
        .room_for_user(room.id, &principal.user_id)
        .await?
        .is_none()
    {
        return Err(BotError::room_forbidden());
    }
    Ok(room)
}

/// owner 才能改房间 / 改成员。
async fn owned_room(
    state: &AppState,
    principal: &Principal,
    raw_id: &str,
) -> Result<Room, BotError> {
    let room_id = parse_uuid(raw_id, "room_id")?;
    let room = load_room_by_id(state, room_id).await?;
    if room.owner_id != principal.user_id {
        return Err(BotError::room_forbidden());
    }
    Ok(room)
}

/// 按 id 取存在的 bot（不要求归属：房间可以拉别的用户的 bot）。
async fn require_bot(state: &AppState, bot_id: Uuid) -> Result<Bot, BotError> {
    state
        .stores
        .bots
        .get_bot(bot_id)
        .await?
        .ok_or_else(|| BotError::NotFound(json!({ "code": "bot_not_found", "bot_id": bot_id })))
}

fn model_unavailable(key: &str, err: &CatalogError) -> BotError {
    let message = match err {
        CatalogError::UnknownModel(_) => format!("未知模型 {key}"),
        CatalogError::Locked { tier, plan } => {
            format!("模型 {key} 需要套餐 tier {tier}，当前套餐 tier {plan}")
        }
        CatalogError::ProviderMissing(provider) => {
            format!("模型 {key} 的 provider {provider} 未配置")
        }
        CatalogError::ProviderUnavailable { provider, .. } => {
            format!("bot 指定的 provider {provider} 下没有模型 {key}")
        }
        CatalogError::KeyMissing(env) => {
            format!("平台未配置模型 {key} 的密钥（环境变量 {env} 未设置）")
        }
        CatalogError::Invalid(reason) => format!("模型清单无效: {reason}"),
    };
    tracing::warn!(model = %key, reason = err.reason(), error = %err, "模型不可用");
    // provider 冲突是对象 detail 的独立 code（与 `/threads` 的回合路径同形状）。
    if let CatalogError::ProviderUnavailable { provider, model } = err {
        return BotError::BadRequest(json!({
            "code": "provider_unavailable",
            "model": model,
            "provider": provider,
            "reason": err.reason(),
            "message": message,
        }));
    }
    BotError::BadRequest(json!({
        "code": "model_unavailable",
        "model": key,
        "reason": err.reason(),
        "message": message,
    }))
}

async fn resolve_model(
    state: &AppState,
    principal: &Principal,
    bot: &Bot,
    requested: Option<&str>,
) -> Result<
    (
        crate::conversation::TurnModel,
        Vec<crate::conversation::TurnModelFallback>,
    ),
    BotError,
> {
    let selected = requested
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| bot.model.clone())
        .unwrap_or_else(|| state.catalog.default_key().to_owned());
    let plan = plan_tier(state, principal).await;
    // 房间的回合同样以 member bot 的身份跑：它的 provider 是硬约束（批次 6d）。
    let bot_provider = bot
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    // issue #187：房间回合同样走完整的降级链。
    let chain = state
        .catalog
        .resolve_chain(&selected, plan, bot_provider)
        .map_err(|err| model_unavailable(&selected, &err))?;
    crate::conversation::build_turn_chain(state, chain).map_err(|err| {
        tracing::error!(model = %selected, error = %err, "模型构造失败");
        state.mark_model_unavailable(&selected);
        BotError::Api(ApiError::ModelInitFailed {
            model: selected.clone(),
            reason: err.to_string(),
        })
    })
}

/// 起跑失败时把 `begin_run` 占住的槽放掉（否则房间会被永久锁住）。
async fn release_run(state: &AppState, thread_id: ThreadId, run_id: RunId, turn_id: TurnId) {
    if let Err(err) = state
        .stores
        .thread
        .append(
            thread_id,
            roostbot_store::ThreadEvent::TurnFinished {
                run_id,
                turn_id,
                status: TurnStatus::Cancelled,
                usage: None,
            },
        )
        .await
    {
        tracing::warn!(%run_id, error = %err, "释放房间回合失败");
    }
}

// ------------------------------------------------------------------ 端点

/// `GET /api/v1/rooms`
pub async fn list_rooms(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, BotError> {
    let limit = query
        .limit
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let rooms = state
        .stores
        .bots
        .list_rooms(&principal.user_id, limit)
        .await?;
    let mut views = Vec::with_capacity(rooms.len());
    for room in &rooms {
        views.push(room_view(&state, room).await?);
    }
    Ok(Json(json!({
        "rooms": views,
        "max_bots": MAX_MEMBERS_PER_ROOM,
    })))
}

/// `POST /api/v1/rooms` —— 建房间 + 一条会话线程 + 初始成员。
pub async fn create_room(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateRoomBody>,
) -> Result<Response, BotError> {
    let name = normalize_name(&body.name)?;
    if body.member_bot_ids.len() > MAX_MEMBERS_PER_ROOM {
        return Err(BotError::Conflict(json!({
            "code": "room_member_limit_reached",
            "limit": MAX_MEMBERS_PER_ROOM,
        })));
    }
    let mut members = Vec::with_capacity(body.member_bot_ids.len());
    for raw in &body.member_bot_ids {
        let bot_id = parse_uuid(raw, "bot_id")?;
        let bot = require_bot(&state, bot_id).await?;
        members.push(bot.id);
    }

    // 房间的会话线程挂在 owner 的 home 工作区下（线程需要真实 workspace 外键）。
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(&state, &principal.user_id))
        .await?;
    let thread_id = ThreadId::now();
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: home.id,
                title: Some(name.clone()),
                parent_thread_id: None,
                // 房间线程不属于某一个 bot：发送者是每轮的成员，见 room_rounds。
                bot_id: None,
                settings: ThreadSettings::default(),
                updated_at: String::new(),
            },
            &principal.user_id,
        )
        .await?;

    let room = state
        .stores
        .bots
        .create_room(
            Room {
                id: Uuid::now_v7(),
                owner_id: principal.user_id.clone(),
                name,
                thread_id,
                created_at: String::new(),
                updated_at: String::new(),
            },
            &members,
        )
        .await?;

    let location = format!("/api/v1/rooms/{}", room.id);
    let mut response = (StatusCode::CREATED, Json(room_view(&state, &room).await?)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/rooms/{room_id}`
pub async fn get_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<RoomView>, BotError> {
    let room = accessible_room(&state, &principal, &raw).await?;
    Ok(Json(room_view(&state, &room).await?))
}

/// `PATCH /api/v1/rooms/{room_id}` —— 目前只能改名。
pub async fn update_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Json(body): Json<UpdateRoomBody>,
) -> Result<Json<RoomView>, BotError> {
    let room = owned_room(&state, &principal, &raw).await?;
    let name = normalize_name(body.name.as_deref().unwrap_or_default())?;
    let updated = state.stores.bots.update_room(room.id, &name).await?;
    Ok(Json(room_view(&state, &updated).await?))
}

/// `POST /api/v1/rooms/{room_id}/members` —— 加一个已存在的 bot（可以是别的用户的）。
pub async fn add_member(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Json(body): Json<AddMemberBody>,
) -> Result<Json<RoomView>, BotError> {
    let room = owned_room(&state, &principal, &raw).await?;
    let bot_id = parse_uuid(&body.bot_id, "bot_id")?;
    let bot = require_bot(&state, bot_id).await?;
    let members = state.stores.bots.room_members(room.id).await?;
    if !members.contains(&bot.id) && members.len() >= MAX_MEMBERS_PER_ROOM {
        return Err(BotError::Conflict(json!({
            "code": "room_member_limit_reached",
            "limit": MAX_MEMBERS_PER_ROOM,
        })));
    }
    state.stores.bots.add_room_member(room.id, bot.id).await?;
    Ok(Json(room_view(&state, &room).await?))
}

/// `DELETE /api/v1/rooms/{room_id}/members/{bot_id}`
pub async fn remove_member(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_room, raw_bot)): Path<(String, String)>,
) -> Result<Json<Value>, BotError> {
    let room = owned_room(&state, &principal, &raw_room).await?;
    let bot_id = parse_uuid(&raw_bot, "bot_id")?;
    if !state
        .stores
        .bots
        .remove_room_member(room.id, bot_id)
        .await?
    {
        return Err(BotError::NotFound(json!({
            "code": "room_member_not_found",
            "bot_id": bot_id,
        })));
    }
    Ok(Json(json!({ "ok": true, "bot_id": bot_id })))
}

/// `GET /api/v1/rooms/{room_id}/log?since_seq=&limit=`
///
/// 日志行是 items 的投影：`sender` 来自 `room_rounds`（items 本身不携带 sender）。
pub async fn get_room_log(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Query(query): Query<LogQuery>,
) -> Result<Json<Value>, BotError> {
    let room = accessible_room(&state, &principal, &raw).await?;
    let since = query.since_seq.unwrap_or(0);
    let limit = query
        .limit
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LOG_LIMIT)
        .min(MAX_LIMIT);

    let stored = state.stores.thread.load(room.thread_id).await?;
    let latest_seq = stored
        .items
        .iter()
        .filter_map(|item| item.seq)
        .max()
        .unwrap_or(0);
    let rounds: HashMap<TurnId, RoomRound> = state
        .stores
        .bots
        .room_rounds(room.id)
        .await?
        .into_iter()
        .map(|round| (round.round_id, round))
        .collect();

    let entries: Vec<Value> = stored
        .items
        .iter()
        // T8b：会话级 system / 技能清单是**模型上下文事实**，不是房间日志内容：
        // 既不回显给用户，也不占用 `limit` 名额。
        .filter(|item| !matches!(item.kind, ItemKind::SystemMessage { .. }))
        .filter(|item| item.seq.unwrap_or(0) > since)
        .take(limit)
        .map(|item| log_entry(room.id, item, rounds.get(&item.turn_id)))
        .collect();

    Ok(Json(
        json!({ "entries": entries, "latest_seq": latest_seq }),
    ))
}

fn log_entry(room_id: Uuid, item: &Item, round: Option<&RoomRound>) -> Value {
    let (sender_type, sender_id, kind) = match &item.kind {
        ItemKind::UserMessage { .. } => (
            "user",
            round.map_or_else(String::new, |round| round.user_id.clone()),
            "message",
        ),
        ItemKind::Error { .. } | ItemKind::SystemMessage { .. } => {
            ("system", "system".to_owned(), "system")
        }
        _ => (
            "bot",
            round
                .and_then(|round| round.bot_id)
                .map_or_else(|| "system".to_owned(), |bot_id| bot_id.to_string()),
            "status",
        ),
    };
    let content = item_content(item);
    json!({
        "seq": item.seq,
        "room_id": room_id,
        "round_id": item.turn_id,
        "sender_type": sender_type,
        "sender_id": sender_id,
        "kind": kind,
        "content": content,
        "created_at": Value::Null,
    })
}

/// item → 一段可读正文。日志行与房间列表预览共用这一处，避免两边措辞漂移。
fn item_content(item: &Item) -> String {
    match &item.kind {
        ItemKind::UserMessage { text, .. }
        | ItemKind::AgentMessage { text }
        | ItemKind::Reasoning { text }
        | ItemKind::Summary { text } => text.clone(),
        ItemKind::ToolCall { name, args, .. } => format!("{name} {args}"),
        ItemKind::ToolResult { preview, .. } => preview.clone(),
        ItemKind::ApprovalRequest { reason, .. } => reason.clone(),
        ItemKind::Plan { steps } => steps
            .iter()
            .map(|step| step.step.clone())
            .collect::<Vec<_>>()
            .join("; "),
        ItemKind::Error { message } => message.clone(),
        // 会话级 system 在列表里已被过滤；万一被单独投影，也只留一行占位。
        ItemKind::SystemMessage { .. } => "（会话系统提示）".to_owned(),
        // 子代理的完成通知：房间消息只回显一行结论。
        ItemKind::SubAgentResult {
            status, summary, ..
        } => {
            if summary.is_empty() {
                format!("子代理 {status}")
            } else {
                format!("子代理 {status}: {summary}")
            }
        }
        // 压缩账本：房间日志回显一行摘要，用户能看出"上下文被压了、丢了几轮"。
        ItemKind::Compaction {
            strategy,
            tokens_before,
            tokens_after,
            dropped_turns,
            ..
        } => format!(
            "上下文已压缩（{strategy}：{tokens_before} → {tokens_after} token，丢弃 {dropped_turns} 轮）"
        ),
        // 请求序列边界：内部归因事实，房间日志只留一行，不打扰用户。
        ItemKind::SeriesMarker { reason, step, .. } => {
            format!("请求序列边界（第 {step} 步：{reason}）")
        }
        // 制品事件（图表标注等）：房间日志只回显类型，不展开 payload。
        ItemKind::Artifact { artifact_type, .. } => format!("制品（{artifact_type}）"),
        // provider 不透明内容（thinking 签名）是模型上下文事实，不是用户可见正文。
        ItemKind::ProviderOpaque { .. } => String::new(),
        // 交棒命令的回写：房间消息是"状态"类，只回显一行摘要。
        ItemKind::CommandOutput {
            status,
            stdout_tail,
            still_running,
            ..
        } => {
            let tail = stdout_tail.lines().last().unwrap_or_default();
            if *still_running {
                format!("命令仍在运行（{status}）")
            } else {
                format!("命令 {status}: {tail}")
            }
        }
    }
}

/// `POST /api/v1/rooms/{room_id}/messages` —— 起一轮，202。
///
/// 这一轮由 `bot_id`（缺省 = 第一个成员）回答；房间没成员时只记一条 user 消息。
pub async fn post_message(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Json(body): Json<SendMessageBody>,
) -> Result<Response, BotError> {
    let room = accessible_room(&state, &principal, &raw).await?;
    let content = body.content.trim();
    if content.is_empty() {
        return Err(BotError::bad_request(json!({ "code": "empty_message" })));
    }
    if content.chars().count() > 20_000 {
        return Err(BotError::bad_request(json!({
            "code": "message_too_long",
            "max_chars": 20_000,
        })));
    }

    let member_ids = state.stores.bots.room_members(room.id).await?;
    let responder = if let Some(raw_bot) = body.bot_id.as_deref() {
        let bot_id = parse_uuid(raw_bot, "bot_id")?;
        if !member_ids.contains(&bot_id) {
            return Err(BotError::Forbidden(json!({
                "code": "bot_not_member",
                "bot_id": bot_id,
            })));
        }
        Some(require_bot(&state, bot_id).await?)
    } else {
        let mut responder = None;
        for bot_id in &member_ids {
            if let Some(bot) = state.stores.bots.get_bot(*bot_id).await? {
                responder = Some(bot);
                break;
            }
        }
        responder
    };
    let model = match &responder {
        Some(bot) => Some(resolve_model(&state, &principal, bot, body.model.as_deref()).await?),
        None => None,
    };

    let thread_id = room.thread_id;
    let run_id = RunId::now();
    // 并发准入的权威在 thread store（同一线程只允许一个 running run）。
    if let Err(err) = state.stores.thread.begin_run(thread_id, run_id).await {
        return match err {
            roostbot_store::StoreError::Conflict(_) => Err(BotError::Conflict(json!({
                "code": "turn_in_progress",
                "room_id": room.id,
                "thread_id": thread_id,
            }))),
            other => Err(other.into()),
        };
    }
    let turn_id = TurnId::now();
    if let Err(err) = state.admission.try_acquire_turn(run_id) {
        release_run(&state, thread_id, run_id, turn_id).await;
        return Err(BotError::Api(err.into()));
    }

    // T8b：会话级 system / 技能清单先于本轮 user item 落库（房间也走同一条
    // 头部不变量：每个房间线程只有一条会话级 system，之后变化才追加）。
    // issue #92：返回值是本回合可用技能名，交给读触发中间件做已知技能校验。
    let known_skills = crate::conversation::sync_session_system(
        &state,
        thread_id,
        turn_id,
        run_id,
        responder.as_ref(),
    )
    .await;
    let (history, turn_index) = match load_history(&state, thread_id).await {
        Ok(prepared) => prepared,
        Err(err) => {
            release_run(&state, thread_id, run_id, turn_id).await;
            return Err(err.into());
        }
    };
    let turn = Turn {
        id: turn_id,
        thread_id,
        run_id,
        index: turn_index,
        status: TurnStatus::Running,
    };
    let user_item = Item {
        seq: None,
        id: roostbot_core::ItemId::now(),
        turn_id,
        status: roostbot_protocol::item::ItemStatus::Completed,
        kind: ItemKind::UserMessage {
            text: content.to_owned(),
            images: Vec::new(),
        },
    };
    let user_item_id = user_item.id;
    if let Err(err) = persist_turn_start(&state, thread_id, run_id, turn, Some(user_item)).await {
        release_run(&state, thread_id, run_id, turn_id).await;
        return Err(err.into());
    }
    if let Err(err) = state
        .stores
        .bots
        .add_round(RoomRound {
            room_id: room.id,
            round_id: turn_id,
            user_id: principal.user_id.clone(),
            bot_id: responder.as_ref().map(|bot| bot.id),
        })
        .await
    {
        release_run(&state, thread_id, run_id, turn_id).await;
        return Err(err.into());
    }

    // 后面还要用 responder 判断这一轮是否有人回答（回显 round_status）。
    let has_responder = responder.is_some();
    match (model, responder) {
        (
            Some((
                crate::conversation::TurnModel {
                    model,
                    context_window,
                    provider,
                    key,
                },
                fallbacks,
            )),
            responder,
        ) => spawn_run(
            &state,
            RunStart {
                thread_id,
                // 房间回合没有工作区上下文（与 vault 发布同一处限制）。
                workspace_id: None,
                run_id,
                turn_id,
                history,
                prompt: Some(content.to_owned()),
                prompt_images: Vec::new(),
                resume: Vec::new(),
                // 房间回合没有消息级技能：技能注入只在线程发送（`POST /messages`）接线。
                skills: Vec::new(),
                // 房间也跑 `sync_session_system`（有会话级 system / 技能清单），
                // 所以读触发同样按清单校验（issue #92）。
                known_skills,
                // 排队的文件评论只在线程发送时领走并注入。
                comments: Vec::new(),
                comment_reading: None,
                model,
                context_window,
                // 房间的发送者是这一轮的成员 bot：它的工具面 / 审批档 / 记忆范围
                // 与私聊线程走同一套装配。
                bot: responder,
                // vault 发布只在 turn.rs 的线程回合路径接线；房间这一轮不写。
                vault_file: None,
                // 房间回合同样不问网关：没有 grant，工具权限用 responder 的 bot 行。
                grant: None,
                source: roostbot_telemetry::RunSource::Room,
                provider,
                model_key: key,
                // 房间回合永远不是子代理（没有父线程、不走角色预设）。
                usage_source: None,
                fallbacks,
                role: None,
                background_subagent: false,
            },
        ),
        (None, _) => {
            // 没有成员可以回答：把这一轮直接收尾，房间不会一直被锁住。
            release_run(&state, thread_id, run_id, turn_id).await;
        }
    }

    // 回显服务端分配的 item seq（GET /log 的游标）。
    let message_seq = state
        .stores
        .thread
        .load(thread_id)
        .await
        .ok()
        .and_then(|stored| {
            stored
                .items
                .iter()
                .find(|item| item.id == user_item_id)
                .and_then(|item| item.seq)
        })
        .unwrap_or(0);

    let mut response = (
        StatusCode::ACCEPTED,
        Json(json!({
            "message_seq": message_seq,
            "round_id": turn_id,
            "round_status": if has_responder { "running" } else { "logged" },
            "run_id": run_id,
            "thread_id": thread_id,
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&format!("/api/v1/threads/{thread_id}"))
            .expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/rooms/{room_id}/stream?last_seq=` —— SSE。
///
/// 帧来自房间线程的 run（turn / item），与 `GET /threads/{id}/events` 同一套协议；
/// `last_seq` 等价于 `after` 游标。
pub async fn stream_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Query(query): Query<StreamQuery>,
) -> Result<Response, BotError> {
    let room = accessible_room(&state, &principal, &raw).await?;

    let run_id = match query.run_id.as_deref() {
        Some(raw_run) => RunId::from_uuid(parse_uuid(raw_run, "run_id")?),
        None => state
            .runs
            .latest_for_thread(room.thread_id)
            .ok_or_else(|| {
                BotError::NotFound(json!({
                    "code": "no_active_round",
                    "room_id": room.id,
                }))
            })?,
    };

    let permit = state.admission.try_acquire_stream()?;
    let after = query.after.or(query.last_seq);
    let FrameSubscription { replay, live } = state
        .runs
        .subscribe(run_id, after)
        .ok_or_else(|| BotError::NotFound(json!({ "code": "run_not_found" })))?;

    // SSE 连接指标：RAII 递减，客户端断连也不会漏减。
    let guard = roostbot_telemetry::SseGuard::new(state.telemetry.clone(), "rooms");
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut guard = guard;
        let mut rx = live;
        for frame in replay {
            // PR #308 review（issue #306）：房间 SSE 有意不转发子代理卡片帧（见
            // `is_subagent_frame`）。回放段与实时段必须用同一套过滤。
            if is_subagent_frame(&frame) {
                continue;
            }
            let terminal = is_terminal(&frame);
            yield Ok::<_, Infallible>(sse_event(&frame));
            if terminal {
                guard.disconnect("turn_completed");
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    if is_subagent_frame(&frame) {
                        continue;
                    }
                    let terminal = is_terminal(&frame);
                    yield Ok::<_, Infallible>(sse_event(&frame));
                    if terminal {
                        guard.disconnect("turn_completed");
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(%run_id, skipped, "房间 SSE 订阅者落后，已跳过若干帧");
                    guard.slow_consumer();
                }
                Err(broadcast::error::RecvError::Closed) => {
                    guard.disconnect("channel_closed");
                    break;
                }
            }
        }
    };

    // SSE 头：少了这两个，部署在 nginx 后面时整段流会被**缓冲到结束**才吐出去
    // （用户看到的就是"模型已经说完，页面还在一个字一个字地出"）。
    // `X-Accel-Buffering: no` 关掉 nginx 的响应缓冲；`no-cache` 防止任何中间层缓存。
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(response)
}

fn is_terminal(frame: &roostbot_protocol::Frame) -> bool {
    matches!(frame.notification, Notification::TurnCompleted { .. })
}

/// 房间 SSE 有意**不**转发子代理卡片帧（PR #308 review（issue #306））。
///
/// `subagent_*` 携带子代理的工具参数/结果、正文与推理；子线程历史是 owner-only
/// （`owned_child`），而房间 SSE 的受众是**所有房间成员**。转发会扩大读取面，
/// 所以房间流在回放段与实时段都过滤掉它们；父 run 自己的帧照常发。
fn is_subagent_frame(frame: &roostbot_protocol::Frame) -> bool {
    matches!(
        frame.notification,
        Notification::SubAgentStarted { .. }
            | Notification::SubAgentToolCall { .. }
            | Notification::SubAgentToolResult { .. }
            | Notification::SubAgentMessage { .. }
            | Notification::SubAgentStatus { .. }
            | Notification::SubAgentDone { .. }
    )
}

fn sse_event(frame: &roostbot_protocol::Frame) -> SseEvent {
    let data = serde_json::to_string(frame).unwrap_or_else(|_| "{}".to_owned());
    SseEvent::default()
        .id(frame_id(frame))
        .event(frame.notification.type_name())
        .data(data)
}

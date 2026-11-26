//! bot：持久身份 + 收件箱（批次 6，契约 7 条）。
//!
//! - `GET/POST /api/v1/bots`、`GET/PATCH/DELETE /api/v1/bots/{bot_id}`；
//! - `GET /api/v1/bots/messages`（bot-to-bot 投递账本，收 + 发）；
//! - `GET /api/v1/bots/messages/stream`（SSE 增量尾巴）。
//!
//! 边界（`docs/batches/batch-06-multi-agent.md` §4）：
//! **bot 是持久身份，线程是它的会话**——bot 行不携带历史，历史在线程的 items 里。
//! 与引擎内的 `subagents`（临时子代理）不是一回事：这里是用户可见、可编辑、可删除的
//! 长期身份。
//!
//! 归属：bot 只属于一个用户，非 owner 一律 404（不区分"不存在"与"无权查看"）。

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use chrono::{SecondsFormat, Utc};
use roostbot_store::{Bot, DmMessage, NewBot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::bot::BotError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/bots", || get(list_bots)),
    route(Method::POST, "/api/v1/bots", || post(create_bot)),
    // 静态段必须写在 `{bot_id}` 之前。
    route(Method::GET, "/api/v1/bots/messages", || get(list_messages)),
    route(Method::GET, "/api/v1/bots/messages/stream", || {
        get(stream_messages)
    }),
    route(Method::GET, "/api/v1/bots/{bot_id}", || get(get_bot)),
    route(Method::PATCH, "/api/v1/bots/{bot_id}", || patch(update_bot)),
    route(Method::DELETE, "/api/v1/bots/{bot_id}", || {
        delete(delete_bot)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 每个用户的 bot 上限（`GET /bots` 回给前端展示）。
pub const MAX_BOTS_PER_USER: usize = 20;
/// 列表默认条数 / 上限（与 `api-v1.md` §1 的分页约定一致）。
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_NAME_CHARS: usize = 120;
/// 允许的 bot 角色。`chief_of_staff` 由服务端派生（v1 不建），手建只允许 `analyst`。
const ROLE_ANALYST: &str = "analyst";
const DEFAULT_RUNTIME: &str = "harness";

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, BotError> {
    Uuid::parse_str(raw).map_err(|_| {
        BotError::bad_request(json!({ "code": "invalid_uuid", "field": field, "value": raw }))
    })
}

// ------------------------------------------------------------------ 视图

/// bot 的线上面。数据库列是 `id`，对外用 `bot_id`（与路径参数、前端一致）。
#[derive(Debug, Clone, Serialize)]
pub struct BotView {
    pub bot_id: Uuid,
    pub user_id: String,
    pub name: String,
    pub role: String,
    pub runtime: String,
    pub model: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl BotView {
    fn of(bot: &Bot) -> Self {
        Self {
            bot_id: bot.id,
            user_id: bot.user_id.clone(),
            name: bot.name.clone(),
            role: bot.role.clone(),
            runtime: bot.runtime.clone(),
            model: bot.model.clone(),
            created_at: bot.created_at.clone(),
            updated_at: bot.updated_at.clone(),
        }
    }
}

/// 一条 bot-to-bot 消息的线上面（`GET /bots/messages` 与 SSE 共用）。
#[derive(Debug, Clone, Serialize)]
pub struct BotMessageView {
    pub message_id: Uuid,
    /// 发送方类型。当前只有 bot 之间的私信，恒为 `bot`。
    pub from_type: &'static str,
    pub from_id: Uuid,
    pub from_user_id: String,
    pub from_name: Option<String>,
    pub to_bot_id: Uuid,
    pub to_name: Option<String>,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

fn message_view(message: &DmMessage, bots: &HashMap<Uuid, Bot>) -> BotMessageView {
    let from = bots.get(&message.from_bot_id);
    if from.is_none() {
        // 发送方被软删：仍保留消息（账本可审计），只把名字留空。
        tracing::debug!(message_id = %message.id, "私信发送方 bot 已不存在");
    }
    BotMessageView {
        message_id: message.id,
        from_type: "bot",
        from_id: message.from_bot_id,
        from_user_id: message.from_user_id.clone(),
        from_name: from.map(|bot| bot.name.clone()),
        to_bot_id: message.to_bot_id,
        to_name: bots.get(&message.to_bot_id).map(|bot| bot.name.clone()),
        kind: message.kind.clone(),
        content: message.content.clone(),
        status: message.status.clone(),
        created_at: message.created_at.clone(),
        delivered_at: message.delivered_at.clone(),
    }
}

/// 批量取 bot，避免每条消息一次查询。
pub(crate) async fn bots_by_id(
    state: &AppState,
    ids: impl IntoIterator<Item = Uuid>,
) -> Result<HashMap<Uuid, Bot>, BotError> {
    let mut map = HashMap::new();
    let unique: HashSet<Uuid> = ids.into_iter().collect();
    for id in unique {
        if let Some(bot) = state.stores.bots.get_bot(id).await? {
            map.insert(id, bot);
        }
    }
    Ok(map)
}

// ------------------------------------------------------------------ 请求体

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// 前端按工作区过滤；v1 的 bot 没有 workspace 列，接受但忽略。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateBotBody {
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// 前端会带 workspace_id；v1 的 bot 归属是用户而不是工作区，接受但忽略。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateBotBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    /// 空字符串 = 清空模型；`null` 与省略 = 不修改。
    #[serde(default)]
    pub model: Option<String>,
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

fn normalize_role(raw: Option<&str>) -> Result<String, BotError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some(ROLE_ANALYST) => Ok(ROLE_ANALYST.to_owned()),
        Some(other) => Err(BotError::bad_request(json!({
            "code": "invalid_role",
            "role": other,
            "allowed": [ROLE_ANALYST],
        }))),
    }
}

fn normalize_runtime(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_RUNTIME)
        .to_owned()
}

fn normalize_model(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

// ------------------------------------------------------------------ 助手

/// 取当前用户的 bot；不存在 / 不属于自己 / 已软删都 404。
async fn owned_bot(state: &AppState, principal: &Principal, raw_id: &str) -> Result<Bot, BotError> {
    let bot_id = parse_uuid(raw_id, "bot_id")?;
    let bot = state
        .stores
        .bots
        .get_bot(bot_id)
        .await?
        .ok_or_else(BotError::bot_not_found)?;
    if bot.user_id != principal.user_id {
        return Err(BotError::bot_not_found());
    }
    Ok(bot)
}

// ------------------------------------------------------------------ 端点

/// `GET /api/v1/bots` —— 当前用户的活 bot，新的在前。
pub async fn list_bots(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, BotError> {
    let limit = query
        .limit
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let bots = state
        .stores
        .bots
        .list_bots(&principal.user_id, limit)
        .await?;
    let views: Vec<BotView> = bots.iter().map(BotView::of).collect();
    Ok(Json(json!({
        "bots": views,
        "max_bots": MAX_BOTS_PER_USER,
    })))
}

/// `POST /api/v1/bots` —— 201 + `Location`。
pub async fn create_bot(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateBotBody>,
) -> Result<Response, BotError> {
    let name = normalize_name(&body.name)?;
    let role = normalize_role(body.role.as_deref())?;
    let runtime = normalize_runtime(body.runtime.as_deref());

    let existing = state
        .stores
        .bots
        .list_bots(&principal.user_id, MAX_BOTS_PER_USER)
        .await?;
    if existing.len() >= MAX_BOTS_PER_USER {
        return Err(BotError::Conflict(json!({
            "code": "bot_limit_reached",
            "limit": MAX_BOTS_PER_USER,
        })));
    }

    let bot = state
        .stores
        .bots
        .create_bot(NewBot {
            id: Uuid::now_v7(),
            user_id: principal.user_id.clone(),
            name,
            role,
            runtime,
            model: normalize_model(body.model.as_deref()),
        })
        .await?;

    let location = format!("/api/v1/bots/{}", bot.id);
    let mut response = (StatusCode::CREATED, Json(BotView::of(&bot))).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/bots/{bot_id}`
pub async fn get_bot(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<BotView>, BotError> {
    let bot = owned_bot(&state, &principal, &raw).await?;
    Ok(Json(BotView::of(&bot)))
}

/// `PATCH /api/v1/bots/{bot_id}` —— 省略的字段保持不变。
pub async fn update_bot(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Json(body): Json<UpdateBotBody>,
) -> Result<Json<BotView>, BotError> {
    let mut bot = owned_bot(&state, &principal, &raw).await?;
    if let Some(name) = body.name.as_deref() {
        bot.name = normalize_name(name)?;
    }
    if let Some(role) = body.role.as_deref() {
        bot.role = normalize_role(Some(role))?;
    }
    if let Some(runtime) = body.runtime.as_deref() {
        bot.runtime = normalize_runtime(Some(runtime));
    }
    if let Some(model) = body.model.as_deref() {
        bot.model = normalize_model(Some(model));
    }
    let updated = state.stores.bots.update_bot(bot).await?;
    Ok(Json(BotView::of(&updated)))
}

/// `DELETE /api/v1/bots/{bot_id}` —— 软删（行保留可审计）。
pub async fn delete_bot(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Value>, BotError> {
    let bot = owned_bot(&state, &principal, &raw).await?;
    if !state
        .stores
        .bots
        .delete_bot(bot.id, &principal.user_id)
        .await?
    {
        return Err(BotError::bot_not_found());
    }
    Ok(Json(json!({ "ok": true, "bot_id": bot.id })))
}

/// `GET /api/v1/bots/messages?limit=` —— 与当前用户相关的私信（收 + 发）。
pub async fn list_messages(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, BotError> {
    let limit = query
        .limit
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let messages = state
        .stores
        .bots
        .list_messages_for_user(&principal.user_id, limit)
        .await?;
    let bots = bots_by_id(
        &state,
        messages
            .iter()
            .flat_map(|message| [message.from_bot_id, message.to_bot_id]),
    )
    .await?;
    let views: Vec<BotMessageView> = messages
        .iter()
        .map(|message| message_view(message, &bots))
        .collect();
    Ok(Json(json!({ "messages": views })))
}

#[derive(Debug, Default, Deserialize)]
pub struct StreamQuery {
    /// ISO 时间游标：只推 `created_at >= after` 的新消息；省略 = 从当前时刻开始。
    #[serde(default)]
    pub after: Option<String>,
    /// 前端按工作区过滤；v1 接受但忽略。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

/// `GET /api/v1/bots/messages/stream?after=` —— SSE 增量尾巴。
///
/// 用轮询而不是 run 扇出：收件箱不是某个 run 的事件，它的真相是 `dm_messages`。
/// 与其它 SSE 一样占一个准入槽，断开即归还。
pub async fn stream_messages(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<StreamQuery>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, BotError> {
    let permit = state.admission.try_acquire_stream()?;
    let state = state.clone();
    let user_id = principal.user_id.clone();
    let mut cursor = query.after.unwrap_or_else(now_rfc3339);

    let stream = async_stream::stream! {
        let _permit = permit;
        let mut seen: HashSet<Uuid> = HashSet::new();
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticker.tick().await;
            match state.stores.bots.list_messages_for_user(&user_id, MAX_LIMIT).await {
                Ok(messages) => {
                    let bots = match bots_by_id(&state, messages.iter()
                        .flat_map(|message| [message.from_bot_id, message.to_bot_id])).await {
                        Ok(bots) => bots,
                        Err(err) => {
                            tracing::warn!(error = %format!("{err:?}"), "收件箱名字解析失败");
                            continue;
                        }
                    };
                    let mut fresh: Vec<_> = messages
                        .into_iter()
                        .filter(|message| message.created_at >= cursor && !seen.contains(&message.id))
                        .collect();
                    // 同一次轮询内按时间正序发出。
                    fresh.sort_by(|left, right| {
                        left.created_at.cmp(&right.created_at).then(left.id.cmp(&right.id))
                    });
                    for message in fresh {
                        let view = message_view(&message, &bots);
                        cursor.clone_from(&message.created_at);
                        seen.insert(message.id);
                        // 长连接的内存上界：只用于去重，丢弃历史不影响正确性
                        // （客户端本来就按 message_id 幂等）。
                        if seen.len() > 4_096 {
                            seen.clear();
                        }
                        let data = serde_json::to_string(&view).unwrap_or_else(|_| "{}".to_owned());
                        yield Ok::<_, Infallible>(
                            SseEvent::default()
                                .id(message.id.to_string())
                                .event("bot_message")
                                .data(data),
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %format!("{err:?}"), "收件箱轮询失败");
                }
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

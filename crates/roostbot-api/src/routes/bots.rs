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
//! 身份层（批次 6b，对齐 dsalpha `112`）：bot 归属一个**工作区**，带
//! persona / avatar / provider / model / skills / tools / approval / memory_scopes /
//! status。它决定这一轮"以谁的身份跑"（见 `crate::bot_resolver`）。
//!
//! 归属：bot 只属于一个用户，非 owner 一律 404（不区分"不存在"与"无权查看"）。
//! **响应里没有内部列**：没有 `deleted_at`（软删由读接口过滤），`provider` 只是
//! provider 的名字（密钥永远不在 bot 行里，见 `docs/contracts/model-catalog.md`）。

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
use roostbot_core::WorkspaceId;
use roostbot_protocol::Workspace;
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
/// 列表类字段（skills / tools / memory_scopes）的条数上限。
const MAX_LIST_ITEMS: usize = 64;
/// HTTP 手建只允许 `analyst`。`chief_of_staff` 是 Home 的**派生身份**：
/// 由 resolver 懒创建（`created_by = "system"`），不接受客户端指定。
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
///
/// 列与 dsalpha 的身份行一一对应；**没有**内部列（`deleted_at` 之类只在存储里）。
#[derive(Debug, Clone, Serialize)]
pub struct BotView {
    pub bot_id: Uuid,
    pub user_id: String,
    /// bot 归属的工作区（Home 的 bot 也有归属）。
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub role: String,
    pub runtime: String,
    pub persona: String,
    pub avatar: Value,
    /// provider 的名字（不是密钥：密钥只在服务端环境里）。
    pub provider: Option<String>,
    pub model: Option<String>,
    /// 技能白名单：非空 = `.agents/skills` 只投影这些名字（空 = 全部已启用）。
    pub skills: Vec<String>,
    pub tools_allow: Vec<String>,
    pub tools_deny: Vec<String>,
    /// `ask` / `edits` / `auto` / `full`。
    pub approval: String,
    /// 记忆范围：回合内裁剪 `.agents/*` 挂载点（空 = 不限制）。
    pub memory_scopes: Vec<String>,
    /// `active` / `paused`（paused 的 bot 不回答，见 `crate::bot_resolver`）。
    pub status: String,
    /// 主会话线程：服务端在**第一次以这个 bot 开线程**时写入，线程被删时清空。
    /// `PATCH /bots/{id}` 仍可显式改（三重语义：缺省 / null / 值）。
    pub primary_thread_id: Option<Uuid>,
    /// `user_id`（用户手建）或 `system`（Home 的 CoS）。
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
}

impl BotView {
    fn of(bot: &Bot) -> Self {
        Self {
            bot_id: bot.id,
            user_id: bot.user_id.clone(),
            workspace_id: bot.workspace_id,
            name: bot.name.clone(),
            role: bot.role.clone(),
            runtime: bot.runtime.clone(),
            persona: bot.persona.clone(),
            avatar: bot.avatar.clone(),
            provider: bot.provider.clone(),
            model: bot.model.clone(),
            skills: bot.skills.clone(),
            tools_allow: bot.tools_allow.clone(),
            tools_deny: bot.tools_deny.clone(),
            approval: bot.approval.as_str().to_owned(),
            memory_scopes: bot.memory_scopes.clone(),
            status: bot.status.as_str().to_owned(),
            primary_thread_id: bot.primary_thread_id,
            created_by: bot.created_by.clone(),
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
    /// 按工作区过滤（批次 6b：bot 现在真的有 workspace 列了）。
    #[serde(default)]
    pub workspace_id: Option<String>,
}

/// `POST /bots` 的请求体。省略的字段走默认值（与数据库默认值一致）。
#[derive(Debug, Deserialize)]
pub struct CreateBotBody {
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// 归属的工作区；省略 = 用户的 Home（每间工作区都可以有自己的 bot）。
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub avatar: Option<Value>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub skills: Option<Vec<String>>,
    #[serde(default)]
    pub tools_allow: Option<Vec<String>>,
    #[serde(default)]
    pub tools_deny: Option<Vec<String>>,
    #[serde(default)]
    pub approval: Option<String>,
    #[serde(default)]
    pub memory_scopes: Option<Vec<String>>,
    #[serde(default)]
    pub status: Option<String>,
}

/// `PATCH /bots/{id}` 的请求体：**部分更新**，三重语义。
///
/// 可空列（`model` / `provider` / `primary_thread_id`）：
/// - 字段缺省 → 不改；
/// - `null` → 清空；
/// - 值 → 改成它（`model` 的 `""` 也视为清空，兼容批次 6 的旧客户端）。
///
/// 非空但带默认值的列（`persona` / `avatar` / `skills` / `tools_allow` / `tools_deny` /
/// `approval` / `memory_scopes` / `status`）：`null` → **恢复默认**
/// （`''` / `{}` / `[]` / `ask` / `["workspace"]` / `active`），值 → 改成它。
///
/// `name` / `role` / `runtime` 不能清空：`null` 与缺省一样是"不改"。
#[derive(Debug, Default, Deserialize)]
pub struct UpdateBotBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub model: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub provider: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub primary_thread_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub persona: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub avatar: Option<Option<Value>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub skills: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub tools_allow: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub tools_deny: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub approval: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub memory_scopes: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "explicit_null")]
    pub status: Option<Option<String>>,
}

/// `Option<Option<T>>` 的三重语义：字段出现（哪怕是 `null`）→ `Some(...)`。
///
/// serde 默认把 `null` 读成 `None`，那样"缺省"与"清空"就没法区分了。
// 三重语义就是 `Option<Option<T>>` 的唯一用途：这里刻意用它（见 `UpdateBotBody`）。
#[allow(clippy::option_option)]
fn explicit_null<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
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

/// 列表类字段：去空白、丢空串、去重（保持顺序），并限制条数。
fn normalize_list(field: &'static str, raw: &[String]) -> Result<Vec<String>, BotError> {
    let mut cleaned: Vec<String> = Vec::with_capacity(raw.len());
    for item in raw {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if !cleaned.iter().any(|existing| existing == item) {
            cleaned.push(item.to_owned());
        }
    }
    if cleaned.len() > MAX_LIST_ITEMS {
        return Err(BotError::bad_request(json!({
            "code": "too_many_items",
            "field": field,
            "limit": MAX_LIST_ITEMS,
        })));
    }
    Ok(cleaned)
}

fn normalize_approval(raw: &str) -> Result<roostbot_store::ApprovalMode, BotError> {
    let raw = raw.trim();
    roostbot_store::ApprovalMode::parse(raw).ok_or_else(|| {
        BotError::bad_request(json!({
            "code": "invalid_approval",
            "approval": raw,
            "allowed": ["ask", "edits", "auto", "full"],
        }))
    })
}

fn normalize_status(raw: &str) -> Result<roostbot_store::BotStatus, BotError> {
    let raw = raw.trim();
    roostbot_store::BotStatus::parse(raw).ok_or_else(|| {
        BotError::bad_request(json!({
            "code": "invalid_status",
            "status": raw,
            "allowed": ["active", "paused"],
        }))
    })
}

/// 头像必须是 JSON 对象（`{}` 是默认值）。
fn normalize_avatar(raw: &Value) -> Result<Value, BotError> {
    if raw.is_object() {
        Ok(raw.clone())
    } else {
        Err(BotError::bad_request(json!({
            "code": "invalid_avatar",
            "hint": "avatar 必须是 JSON 对象",
        })))
    }
}

/// `primary_thread_id` 的可选 UUID。
fn normalize_thread_ref(raw: Option<&str>) -> Result<Option<Uuid>, BotError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(raw) => Uuid::parse_str(raw).map(Some).map_err(|_| {
            BotError::bad_request(json!({
                "code": "invalid_uuid",
                "field": "primary_thread_id",
                "value": raw,
            }))
        }),
    }
}

fn default_memory_scopes() -> Vec<String> {
    roostbot_store::DEFAULT_MEMORY_SCOPES
        .iter()
        .map(|scope| (*scope).to_owned())
        .collect()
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

/// 建 bot 时的工作区归属。
///
/// 显式指定 → 必须是**自己的**工作区（别人的 → 400 `workspace_not_found`，
/// 不泄露它是否存在）；省略 → 自己的 Home（`ensure_home` 幂等）。
async fn bot_workspace(
    state: &AppState,
    principal: &Principal,
    raw: Option<&str>,
) -> Result<Workspace, BotError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(
                state,
                &principal.user_id,
            ))
            .await?);
    };
    let workspace_id = parse_uuid(raw, "workspace_id")?;
    state
        .stores
        .workspace
        .get(WorkspaceId::from_uuid(workspace_id))
        .await?
        .filter(|workspace| workspace.owner_id == principal.user_id)
        .ok_or_else(|| {
            BotError::bad_request(json!({
                "code": "workspace_not_found",
                "workspace_id": workspace_id,
            }))
        })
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
    // 工作区过滤（批次 6b）：bot 现在真的有归属，过滤在服务端做。
    let workspace = query
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|raw| parse_uuid(raw, "workspace_id"))
        .transpose()?;
    let bots: Vec<Bot> = bots
        .into_iter()
        .filter(|bot| workspace.is_none_or(|workspace| bot.workspace_id == Some(workspace)))
        .collect();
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

    // 归属的工作区（批次 6b：bot 是身份层，Home 的 bot 也有归属）。
    // 省略 = 用户的 Home：手建的 bot 不指定工作区时，落在"用户自己的地方"。
    let workspace = bot_workspace(&state, &principal, body.workspace_id.as_deref()).await?;
    let approval = match body.approval.as_deref() {
        Some(raw) => normalize_approval(raw)?,
        None => roostbot_store::ApprovalMode::default(),
    };
    let status = match body.status.as_deref() {
        Some(raw) => normalize_status(raw)?,
        None => roostbot_store::BotStatus::default(),
    };
    let avatar = match &body.avatar {
        Some(avatar) => normalize_avatar(avatar)?,
        None => json!({}),
    };

    let bot = state
        .stores
        .bots
        .create_bot(NewBot {
            id: Uuid::now_v7(),
            user_id: principal.user_id.clone(),
            workspace_id: Some(workspace.id.as_uuid()),
            name,
            role,
            runtime,
            persona: body
                .persona
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_owned(),
            avatar,
            provider: normalize_model(body.provider.as_deref()),
            model: normalize_model(body.model.as_deref()),
            skills: normalize_list("skills", body.skills.as_deref().unwrap_or_default())?,
            tools_allow: normalize_list(
                "tools_allow",
                body.tools_allow.as_deref().unwrap_or_default(),
            )?,
            tools_deny: normalize_list(
                "tools_deny",
                body.tools_deny.as_deref().unwrap_or_default(),
            )?,
            approval,
            memory_scopes: match body.memory_scopes.as_deref() {
                Some(scopes) => normalize_list("memory_scopes", scopes)?,
                None => default_memory_scopes(),
            },
            status,
            primary_thread_id: None,
            created_by: principal.user_id.clone(),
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

/// `PATCH /api/v1/bots/{bot_id}` —— 部分更新，见 [`UpdateBotBody`] 的三重语义。
///
/// 暂停/恢复也走这里：`{"status": "paused"}`。paused 之后发送会 409 `bot_paused`，
/// 但线程与历史仍然可读。
///
/// `workspace_id` **不可改**：bot 属于一个地方；搬地方等于换身份（不在 v1 的范围）。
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
    // 可空列：`Some(None)` = 清空，`Some(Some(v))` = 改，`None` = 不改。
    if let Some(model) = &body.model {
        bot.model = normalize_model(model.as_deref());
    }
    if let Some(provider) = &body.provider {
        bot.provider = normalize_model(provider.as_deref());
    }
    if let Some(thread_ref) = &body.primary_thread_id {
        bot.primary_thread_id = normalize_thread_ref(thread_ref.as_deref())?;
    }
    // 非空但带默认值的列：`null` = 恢复默认。
    if let Some(persona) = &body.persona {
        let next = persona.as_deref().map_or("", str::trim);
        bot.persona.clear();
        bot.persona.push_str(next);
    }
    if let Some(avatar) = &body.avatar {
        bot.avatar = match avatar {
            Some(avatar) => normalize_avatar(avatar)?,
            None => json!({}),
        };
    }
    if let Some(skills) = &body.skills {
        bot.skills = normalize_list("skills", skills.as_deref().unwrap_or_default())?;
    }
    if let Some(tools_allow) = &body.tools_allow {
        bot.tools_allow =
            normalize_list("tools_allow", tools_allow.as_deref().unwrap_or_default())?;
    }
    if let Some(tools_deny) = &body.tools_deny {
        bot.tools_deny = normalize_list("tools_deny", tools_deny.as_deref().unwrap_or_default())?;
    }
    if let Some(approval) = &body.approval {
        bot.approval = match approval {
            Some(raw) => normalize_approval(raw)?,
            None => roostbot_store::ApprovalMode::default(),
        };
    }
    if let Some(scopes) = &body.memory_scopes {
        bot.memory_scopes = match scopes {
            Some(scopes) => normalize_list("memory_scopes", scopes)?,
            None => default_memory_scopes(),
        };
    }
    if let Some(status) = &body.status {
        bot.status = match status {
            Some(raw) => normalize_status(raw)?,
            None => roostbot_store::BotStatus::default(),
        };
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

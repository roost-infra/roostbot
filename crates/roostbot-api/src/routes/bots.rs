//! bot：持久身份 + 收件箱（批次 6，契约 7 条）。
//!
//! - `GET/POST /api/v1/bots`、`GET/PATCH/DELETE /api/v1/bots/{bot_id}`；
//! - `GET /api/v1/bots/{bot_id}/versions`（issue #240：身份字段的编辑审计）；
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
//! **`created_by = system` 的 bot（Home 的 CoS）只读**：读接口照常，PATCH/DELETE
//! 与别人的 bot 同口径 404——前端把只读画出来，后端必须自己拒绝（issue #240）。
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
use roostbot_store::{Bot, BotVersion, DmMessage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::bot_resolver::SYSTEM_CREATOR;
use crate::bots_service::{
    self, BotDraft, default_memory_scopes, normalize_approval, normalize_avatar, normalize_list,
    normalize_model, normalize_name, normalize_role, normalize_runtime, normalize_status,
    normalize_thread_ref, parse_uuid,
};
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
    // 比 `{bot_id}` 多一段，二者不冲突；放在它后面只为保持 CRUD 分组。
    route(Method::GET, "/api/v1/bots/{bot_id}/versions", || {
        get(list_versions)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 每个用户的 bot 上限（`GET /bots` 回给前端展示）。
pub use crate::bots_service::MAX_BOTS_PER_USER;
/// 列表默认条数 / 上限（与 `api-v1.md` §1 的分页约定一致）。
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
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

/// 一条 bot 编辑审计的线上面（`GET /bots/{bot_id}/versions`）。
///
/// 与迁移 `0057_bot_versions.sql` 一一对应；`value` 是该字段的新值。
#[derive(Debug, Clone, Serialize)]
pub struct BotVersionView {
    pub version_id: Uuid,
    pub bot_id: Uuid,
    /// 变化的字段名（`persona` / `model` / `approval` …）。
    pub field: String,
    pub value: Value,
    /// 谁改的：`user_id` / `system`。
    pub actor: String,
    pub created_at: String,
}

impl BotVersionView {
    fn of(version: &BotVersion) -> Self {
        Self {
            version_id: version.id,
            bot_id: version.bot_id,
            field: version.field.clone(),
            value: version.value.clone(),
            actor: version.actor.clone(),
            created_at: version.created_at.clone(),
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

impl From<CreateBotBody> for BotDraft {
    fn from(body: CreateBotBody) -> Self {
        Self {
            name: body.name,
            role: body.role,
            runtime: body.runtime,
            model: body.model,
            workspace_id: body.workspace_id,
            persona: body.persona,
            avatar: body.avatar,
            provider: body.provider,
            skills: body.skills,
            tools_allow: body.tools_allow,
            tools_deny: body.tools_deny,
            approval: body.approval,
            memory_scopes: body.memory_scopes,
            status: body.status,
        }
    }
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

/// 可写入口：`created_by = system` 的 bot（Home 的 CoS）只读。
///
/// 与"别人的 bot"同一口径返回 404：不泄露存在性，也不给直接 PATCH/DELETE 留后门
/// （前端只是把只读画出来，后端必须自己拒绝，issue #240）。
fn ensure_mutable(bot: &Bot) -> Result<(), BotError> {
    if bot.created_by == SYSTEM_CREATOR {
        return Err(BotError::bot_not_found());
    }
    Ok(())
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
    // 工作区过滤（批次 6b）：bot 现在真的有归属，过滤在服务端做。
    let workspace = query
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|raw| parse_uuid(raw, "workspace_id"))
        .transpose()?;
    let bots =
        bots_service::list_in_workspace(&state, &principal.user_id, workspace, limit).await?;
    let views: Vec<BotView> = bots.iter().map(BotView::of).collect();
    Ok(Json(json!({
        "bots": views,
        "max_bots": MAX_BOTS_PER_USER,
    })))
}

/// `POST /api/v1/bots` —— 201 + `Location`。
///
/// 实现全在 [`crate::bots_service::create`]：agent 的 `create_bot` 工具走同一份
/// 校验与默认值（薄包装），这里只负责线上面与响应头。
pub async fn create_bot(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateBotBody>,
) -> Result<Response, BotError> {
    let bot = bots_service::create(&state, &principal.user_id, BotDraft::from(body)).await?;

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
///
/// 每个真实变化都会写成一行 `bot_versions`（actor = 当前用户）；同值 PATCH 不写。
pub async fn update_bot(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Json(body): Json<UpdateBotBody>,
) -> Result<Json<BotView>, BotError> {
    let mut bot = owned_bot(&state, &principal, &raw).await?;
    ensure_mutable(&bot)?;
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
    let updated = state
        .stores
        .bots
        .update_bot(bot, &principal.user_id)
        .await?;
    Ok(Json(BotView::of(&updated)))
}

/// `DELETE /api/v1/bots/{bot_id}` —— 软删（行保留可审计）。
///
/// 软删不写 `bot_versions`：删除本身不是身份字段的修改；版本行随 bot 行保留在库里。
pub async fn delete_bot(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Value>, BotError> {
    let bot = owned_bot(&state, &principal, &raw).await?;
    ensure_mutable(&bot)?;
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

/// `GET /api/v1/bots/{bot_id}/versions?limit=` 的查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct VersionsQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `GET /api/v1/bots/{bot_id}/versions` —— 身份字段的编辑审计，新的在前。
///
/// 只有值真的变了的字段各有一行（写入时在同一事务里 diff），`actor` 是改的人。
/// bot 软删后版本行仍在库里保留，但 bot 本身不可读即 404，接口也随之不可读。
pub async fn list_versions(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Query(query): Query<VersionsQuery>,
) -> Result<Json<Value>, BotError> {
    let bot = owned_bot(&state, &principal, &raw).await?;
    let limit = query
        .limit
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let versions = state.stores.bots.list_bot_versions(bot.id, limit).await?;
    let views: Vec<BotVersionView> = versions.iter().map(BotVersionView::of).collect();
    Ok(Json(json!({ "versions": views })))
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

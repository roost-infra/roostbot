//! 私信（guest DM）：邀请 → 接受 → 双向发消息（批次 6，契约 10 条）。
//!
//! - `GET /dm/contacts`、`POST /dm/contacts/{peer_bot_id}/block|send`；
//! - `GET/POST /dm/invites`、`DELETE /dm/invites/{invite_id}`；
//! - `GET /dm/requests`、`POST /dm/requests/{peer_bot_id}/accept|decline`；
//! - `GET /dm/sent`。
//!
//! **dm 的每段对话是一条 thread**：一对 bot 共享一条 `dm_threads.thread_id`，
//! 每条消息同时写进这条线程的 items（会话可回放）与 `dm_messages`（投递账本，
//! 供 `/dm/sent`、`/bots/messages` 读取）。`parent_thread_id` 不参与 DM。
//!
//! 联系人每个方向一行；接受 / 拒绝同时改两个方向。被拉黑后发送 **403**
//! （`dm_blocked`）；未接受的联系人发送 **403**（`dm_not_accepted`）。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use chrono::Utc;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::{Bot, DmContact, DmContactStatus, DmInvite, DmInviteStatus, DmMessage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::conversation::{home_workspace, load_history, persist_turn_start};
use crate::error::bot::BotError;
use crate::routes::bots::bots_by_id;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/dm/contacts", || get(list_contacts)),
    route(
        Method::POST,
        "/api/v1/dm/contacts/{peer_bot_id}/block",
        || post(block_peer),
    ),
    route(
        Method::POST,
        "/api/v1/dm/contacts/{peer_bot_id}/send",
        || post(send_message),
    ),
    route(Method::GET, "/api/v1/dm/invites", || get(list_invites)),
    route(Method::POST, "/api/v1/dm/invites", || post(create_invite)),
    route(Method::DELETE, "/api/v1/dm/invites/{invite_id}", || {
        delete(revoke_invite)
    }),
    route(Method::GET, "/api/v1/dm/requests", || get(list_requests)),
    route(
        Method::POST,
        "/api/v1/dm/requests/{peer_bot_id}/accept",
        || post(accept_request),
    ),
    route(
        Method::POST,
        "/api/v1/dm/requests/{peer_bot_id}/decline",
        || post(decline_request),
    ),
    route(Method::GET, "/api/v1/dm/sent", || get(list_sent)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_CONTENT_CHARS: usize = 20_000;
const DEFAULT_INVITE_HOURS: i64 = 168;
const MAX_INVITE_HOURS: i64 = 24 * 365;
const MAX_INVITE_USES: u32 = 1_000;

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, BotError> {
    Uuid::parse_str(raw).map_err(|_| {
        BotError::bad_request(json!({ "code": "invalid_uuid", "field": field, "value": raw }))
    })
}

fn limit_of(raw: Option<usize>) -> usize {
    raw.filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT)
}

// ------------------------------------------------------------------ 视图

#[derive(Debug, Clone, Serialize)]
pub struct ContactView {
    pub owner_user_id: String,
    pub bot_id: Uuid,
    pub peer_bot_id: Uuid,
    pub peer_user_id: Option<String>,
    pub status: &'static str,
    pub invite_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
    pub peer_bot_name: Option<String>,
    pub peer_bot_status: Option<&'static str>,
}

async fn contact_views(
    state: &AppState,
    contacts: &[DmContact],
) -> Result<Vec<ContactView>, BotError> {
    let bots = bots_by_id(state, contacts.iter().map(|contact| contact.peer_bot_id)).await?;
    Ok(contacts
        .iter()
        .map(|contact| {
            let peer = bots.get(&contact.peer_bot_id);
            ContactView {
                owner_user_id: contact.owner_user_id.clone(),
                bot_id: contact.bot_id,
                peer_bot_id: contact.peer_bot_id,
                peer_user_id: peer.map(|bot| bot.user_id.clone()),
                status: contact.status.as_str(),
                invite_id: contact.invite_id,
                created_at: contact.created_at.clone(),
                updated_at: contact.updated_at.clone(),
                peer_bot_name: peer.map(|bot| bot.name.clone()),
                peer_bot_status: peer.map(|_| "active"),
            }
        })
        .collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct InviteView {
    pub invite_id: Uuid,
    pub bot_id: Uuid,
    /// 邀请 token。只有 owner 读得到（列表接口也要求 `bot_id` 属于自己）。
    pub token: String,
    /// 邀请链接；服务端不知道前端域名，v1 恒为 null，由前端拼。
    pub url: Option<String>,
    pub expires_at: Option<String>,
    pub max_uses: u32,
    pub uses: u32,
    pub status: &'static str,
    pub created_at: String,
}

impl InviteView {
    fn of(invite: &DmInvite) -> Self {
        Self {
            invite_id: invite.id,
            bot_id: invite.bot_id,
            token: invite.token.clone(),
            url: None,
            expires_at: invite.expires_at.clone(),
            max_uses: invite.max_uses,
            uses: invite.uses,
            status: invite.status.as_str(),
            created_at: invite.created_at.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageView {
    pub message_id: Uuid,
    pub from_type: &'static str,
    pub from_id: Uuid,
    pub from_user_id: String,
    pub from_name: Option<String>,
    pub external: bool,
    pub to_bot_id: Uuid,
    pub to_name: Option<String>,
    pub to_user_id: Option<String>,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

async fn message_views(
    state: &AppState,
    messages: &[DmMessage],
) -> Result<Vec<MessageView>, BotError> {
    let bots = bots_by_id(
        state,
        messages
            .iter()
            .flat_map(|message| [message.from_bot_id, message.to_bot_id]),
    )
    .await?;
    Ok(messages
        .iter()
        .map(|message| MessageView {
            message_id: message.id,
            from_type: "bot",
            from_id: message.from_bot_id,
            from_user_id: message.from_user_id.clone(),
            from_name: bots.get(&message.from_bot_id).map(|bot| bot.name.clone()),
            external: true,
            to_bot_id: message.to_bot_id,
            to_name: bots.get(&message.to_bot_id).map(|bot| bot.name.clone()),
            to_user_id: bots.get(&message.to_bot_id).map(|bot| bot.user_id.clone()),
            kind: message.kind.clone(),
            content: message.content.clone(),
            status: message.status.clone(),
            created_at: message.created_at.clone(),
            delivered_at: message.delivered_at.clone(),
        })
        .collect())
}

// ------------------------------------------------------------------ 请求体

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BotBody {
    pub bot_id: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateInviteBody {
    pub bot_id: String,
    #[serde(default)]
    pub expires_in_hours: Option<i64>,
    #[serde(default)]
    pub max_uses: Option<u32>,
    /// 同时把这张名片发给某个 peer：建立一对 pending 联系人（对方 accept）。
    #[serde(default)]
    pub peer_bot_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SendBody {
    pub bot_id: String,
    pub content: String,
    #[serde(default)]
    pub kind: Option<String>,
}

// ------------------------------------------------------------------ 助手

/// 取当前用户自己的 bot；不存在 / 不属于自己 / 已软删都 404。
async fn own_bot(state: &AppState, principal: &Principal, raw: &str) -> Result<Bot, BotError> {
    let bot_id = parse_uuid(raw, "bot_id")?;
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

async fn peer_bot(state: &AppState, raw: &str) -> Result<Bot, BotError> {
    let peer_id = parse_uuid(raw, "peer_bot_id")?;
    state
        .stores
        .bots
        .get_bot(peer_id)
        .await?
        .ok_or_else(|| BotError::NotFound(json!({ "code": "bot_not_found", "bot_id": peer_id })))
}

fn bot_id_from_query(raw: Option<&str>) -> Result<Uuid, BotError> {
    raw.ok_or_else(|| BotError::bad_request(json!({ "code": "bot_id_required" })))
        .and_then(|raw| parse_uuid(raw, "bot_id"))
}

/// 发送前的联系人判定：被拉黑优先于未接受。
async fn ensure_can_send(
    state: &AppState,
    bot_id: Uuid,
    peer_bot_id: Uuid,
) -> Result<DmContactStatus, BotError> {
    let mine = state.stores.bots.get_contact(bot_id, peer_bot_id).await?;
    let theirs = state.stores.bots.get_contact(peer_bot_id, bot_id).await?;
    let blocked = [&mine, &theirs]
        .into_iter()
        .flatten()
        .any(|contact| contact.status == DmContactStatus::Blocked);
    if blocked {
        return Err(BotError::dm_blocked());
    }
    let accepted = [&mine, &theirs]
        .into_iter()
        .flatten()
        .any(|contact| contact.status == DmContactStatus::Accepted);
    if !accepted {
        return Err(BotError::dm_not_accepted());
    }
    Ok(DmContactStatus::Accepted)
}

/// 取（或懒建）一对 bot 的 DM 线程。
async fn ensure_dm_thread(
    state: &AppState,
    principal: &Principal,
    my: &Bot,
    peer: &Bot,
) -> Result<ThreadId, BotError> {
    if let Some(thread) = state.stores.bots.dm_thread_for(my.id, peer.id).await? {
        return Ok(thread.thread_id);
    }
    // 线程挂在发起方的 home 工作区下（threads.workspace_id 有外键）。
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(state, &principal.user_id))
        .await?;
    let thread_id = ThreadId::now();
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: home.id,
                title: Some(format!("DM {} ↔ {}", my.name, peer.name)),
                parent_thread_id: None,
                // DM 线程是两个 bot 之间的会话，不归属于其中任何一个。
                bot_id: None,
                settings: ThreadSettings::default(),
                updated_at: String::new(),
            },
            &principal.user_id,
        )
        .await?;
    // 竞态：另一条请求可能先建好了映射。以存储返回的为准（多建的那条线程变成孤儿）。
    let thread = state
        .stores
        .bots
        .ensure_dm_thread(thread_id, my.id, peer.id)
        .await?;
    Ok(thread.thread_id)
}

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
        tracing::warn!(%run_id, error = %err, "释放 DM 回合失败");
    }
}

fn request_result(status: &'static str, peer_bot_id: Uuid) -> Value {
    json!({
        "contact_status": status,
        "peer_bot_id": peer_bot_id,
        "pending_messages": 0,
        "failed_messages": 0,
    })
}

// ------------------------------------------------------------------ 端点

/// `GET /api/v1/dm/contacts?status=`
pub async fn list_contacts(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, BotError> {
    let status = match query.status.as_deref() {
        None => None,
        Some(raw) => Some(DmContactStatus::parse(raw).ok_or_else(|| {
            BotError::bad_request(json!({ "code": "invalid_status", "status": raw }))
        })?),
    };
    let contacts = state
        .stores
        .bots
        .list_contacts(&principal.user_id, status, limit_of(query.limit))
        .await?;
    Ok(Json(json!({
        "contacts": contact_views(&state, &contacts).await?,
    })))
}

/// `GET /api/v1/dm/requests` —— 待我接受的请求。
pub async fn list_requests(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, BotError> {
    let requests = state
        .stores
        .bots
        .list_requests(&principal.user_id, limit_of(query.limit))
        .await?;
    Ok(Json(json!({
        "contacts": contact_views(&state, &requests).await?,
    })))
}

/// `POST /api/v1/dm/invites` —— 铸一张邀请名片（可选同时发出请求）。
pub async fn create_invite(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateInviteBody>,
) -> Result<Response, BotError> {
    let my = own_bot(&state, &principal, &body.bot_id).await?;
    let max_uses = body.max_uses.unwrap_or(1);
    if max_uses == 0 || max_uses > MAX_INVITE_USES {
        return Err(BotError::bad_request(json!({
            "code": "invalid_max_uses",
            "max": MAX_INVITE_USES,
        })));
    }
    let hours = body.expires_in_hours.unwrap_or(DEFAULT_INVITE_HOURS);
    if hours > MAX_INVITE_HOURS {
        return Err(BotError::bad_request(json!({
            "code": "invalid_expires_in_hours",
            "max": MAX_INVITE_HOURS,
        })));
    }
    let expires_at = (hours > 0).then(|| {
        (Utc::now() + chrono::TimeDelta::hours(hours))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    });

    // 先把 peer / 联系人状态校验完，再铸邀请：失败的请求不该留下名片。
    let peer = match body.peer_bot_id.as_deref() {
        None => None,
        Some(raw_peer) => {
            let peer = peer_bot(&state, raw_peer).await?;
            if peer.id == my.id {
                return Err(BotError::bad_request(json!({ "code": "dm_self" })));
            }
            let mine = state.stores.bots.get_contact(my.id, peer.id).await?;
            let theirs = state.stores.bots.get_contact(peer.id, my.id).await?;
            let statuses: Vec<DmContactStatus> = [mine.as_ref(), theirs.as_ref()]
                .into_iter()
                .flatten()
                .map(|contact| contact.status)
                .collect();
            if statuses.contains(&DmContactStatus::Blocked) {
                return Err(BotError::dm_blocked());
            }
            if statuses.contains(&DmContactStatus::Accepted) {
                return Err(BotError::Conflict(json!({
                    "code": "dm_contact_exists",
                    "peer_bot_id": peer.id,
                })));
            }
            if statuses.contains(&DmContactStatus::Pending) {
                return Err(BotError::Conflict(json!({
                    "code": "dm_request_pending",
                    "peer_bot_id": peer.id,
                })));
            }
            Some(peer)
        }
    };

    let invite = state
        .stores
        .bots
        .create_invite(DmInvite {
            id: Uuid::now_v7(),
            bot_id: my.id,
            created_by: principal.user_id.clone(),
            // 一次性名片 token：UUIDv7 足够长，且不需要额外熵源。
            token: Uuid::now_v7().to_string(),
            expires_at,
            max_uses,
            uses: 0,
            status: DmInviteStatus::Active,
            created_at: String::new(),
        })
        .await?;

    if let Some(peer) = peer {
        // 两个方向各一行：对方才能在 /dm/requests 里看到并接受。
        let now = now_rfc3339();
        state
            .stores
            .bots
            .upsert_contact(DmContact {
                id: Uuid::now_v7(),
                owner_user_id: principal.user_id.clone(),
                bot_id: my.id,
                peer_bot_id: peer.id,
                status: DmContactStatus::Pending,
                invite_id: Some(invite.id),
                initiated_by: my.id,
                created_at: now.clone(),
                updated_at: now,
            })
            .await?;
        state
            .stores
            .bots
            .upsert_contact(DmContact {
                id: Uuid::now_v7(),
                owner_user_id: peer.user_id.clone(),
                bot_id: peer.id,
                peer_bot_id: my.id,
                status: DmContactStatus::Pending,
                invite_id: Some(invite.id),
                initiated_by: my.id,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await?;
    }

    let mut response = (StatusCode::CREATED, Json(InviteView::of(&invite))).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&format!("/api/v1/dm/invites/{}", invite.id))
            .expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/dm/invites?bot_id=`
pub async fn list_invites(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<InviteView>>, BotError> {
    let bot_id = bot_id_from_query(query.bot_id.as_deref())?;
    let bot = state
        .stores
        .bots
        .get_bot(bot_id)
        .await?
        .ok_or_else(BotError::bot_not_found)?;
    if bot.user_id != principal.user_id {
        return Err(BotError::bot_not_found());
    }
    let invites = state.stores.bots.list_invites(bot_id).await?;
    Ok(Json(invites.iter().map(InviteView::of).collect()))
}

/// `DELETE /api/v1/dm/invites/{invite_id}` —— 撤销（软删）。
pub async fn revoke_invite(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Value>, BotError> {
    let invite_id = parse_uuid(&raw, "invite_id")?;
    if !state
        .stores
        .bots
        .revoke_invite(invite_id, &principal.user_id)
        .await?
    {
        return Err(BotError::invite_not_found());
    }
    Ok(Json(json!({ "ok": true, "invite_id": invite_id })))
}

/// `POST /api/v1/dm/requests/{peer_bot_id}/accept`
pub async fn accept_request(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_peer): Path<String>,
    Json(body): Json<BotBody>,
) -> Result<Json<Value>, BotError> {
    let my = own_bot(&state, &principal, &body.bot_id).await?;
    let peer = peer_bot(&state, &raw_peer).await?;
    let mine = state
        .stores
        .bots
        .get_contact(my.id, peer.id)
        .await?
        .ok_or_else(|| {
            BotError::NotFound(json!({ "code": "dm_request_not_found", "peer_bot_id": peer.id }))
        })?;
    if mine.status != DmContactStatus::Pending || mine.initiated_by == my.id {
        return Err(BotError::NotFound(json!({
            "code": "dm_request_not_found",
            "peer_bot_id": peer.id,
        })));
    }
    if !state.stores.bots.accept_contact(my.id, peer.id).await? {
        return Err(BotError::NotFound(json!({
            "code": "dm_request_not_found",
            "peer_bot_id": peer.id,
        })));
    }
    Ok(Json(request_result("accepted", peer.id)))
}

/// `POST /api/v1/dm/requests/{peer_bot_id}/decline`
pub async fn decline_request(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_peer): Path<String>,
    Json(body): Json<BotBody>,
) -> Result<Json<Value>, BotError> {
    let my = own_bot(&state, &principal, &body.bot_id).await?;
    let peer = peer_bot(&state, &raw_peer).await?;
    let mine = state
        .stores
        .bots
        .get_contact(my.id, peer.id)
        .await?
        .ok_or_else(|| {
            BotError::NotFound(json!({ "code": "dm_request_not_found", "peer_bot_id": peer.id }))
        })?;
    if mine.status != DmContactStatus::Pending || mine.initiated_by == my.id {
        return Err(BotError::NotFound(json!({
            "code": "dm_request_not_found",
            "peer_bot_id": peer.id,
        })));
    }
    state.stores.bots.decline_contact(my.id, peer.id).await?;
    Ok(Json(request_result("declined", peer.id)))
}

/// `POST /api/v1/dm/contacts/{peer_bot_id}/block`
pub async fn block_peer(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_peer): Path<String>,
    Json(body): Json<BotBody>,
) -> Result<Json<Value>, BotError> {
    let my = own_bot(&state, &principal, &body.bot_id).await?;
    let peer = peer_bot(&state, &raw_peer).await?;
    if peer.id == my.id {
        return Err(BotError::bad_request(json!({ "code": "dm_self" })));
    }
    let existing = state.stores.bots.get_contact(my.id, peer.id).await?;
    let now = now_rfc3339();
    state
        .stores
        .bots
        .upsert_contact(DmContact {
            id: existing
                .as_ref()
                .map_or_else(Uuid::now_v7, |contact| contact.id),
            owner_user_id: principal.user_id.clone(),
            bot_id: my.id,
            peer_bot_id: peer.id,
            status: DmContactStatus::Blocked,
            invite_id: existing.as_ref().and_then(|contact| contact.invite_id),
            initiated_by: existing
                .as_ref()
                .map_or(my.id, |contact| contact.initiated_by),
            created_at: existing
                .as_ref()
                .map_or_else(|| now.clone(), |contact| contact.created_at.clone()),
            updated_at: now,
        })
        .await?;
    Ok(Json(request_result("blocked", peer.id)))
}

/// `POST /api/v1/dm/contacts/{peer_bot_id}/send` —— 双向私信。
pub async fn send_message(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_peer): Path<String>,
    Json(body): Json<SendBody>,
) -> Result<Json<Value>, BotError> {
    let my = own_bot(&state, &principal, &body.bot_id).await?;
    let peer = peer_bot(&state, &raw_peer).await?;
    if peer.id == my.id {
        return Err(BotError::bad_request(json!({ "code": "dm_self" })));
    }
    ensure_can_send(&state, my.id, peer.id).await?;

    let content = body.content.trim();
    if content.is_empty() || content.chars().count() > MAX_CONTENT_CHARS {
        return Err(BotError::bad_request(json!({
            "code": "invalid_content",
            "max_chars": MAX_CONTENT_CHARS,
        })));
    }
    let kind = body
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("message")
        .to_owned();
    if kind.chars().count() > 32 {
        return Err(BotError::bad_request(json!({ "code": "invalid_kind" })));
    }

    let thread_id = ensure_dm_thread(&state, &principal, &my, &peer).await?;
    let run_id = RunId::now();
    let turn_id = TurnId::now();
    if let Err(err) = state.stores.thread.begin_run(thread_id, run_id).await {
        return match err {
            roostbot_store::StoreError::Conflict(_) => Err(BotError::Conflict(json!({
                "code": "dm_thread_busy",
                "thread_id": thread_id,
            }))),
            other => Err(other.into()),
        };
    }
    let (_, turn_index) = match load_history(&state, thread_id).await {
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
    let item = Item {
        seq: None,
        id: roostbot_core::ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        kind: ItemKind::UserMessage {
            text: content.to_owned(),
            images: Vec::new(),
        },
    };
    if let Err(err) = persist_turn_start(&state, thread_id, run_id, turn, Some(item)).await {
        release_run(&state, thread_id, run_id, turn_id).await;
        return Err(err.into());
    }

    // 投递账本与回合终态：DM 没有引擎回答，这一轮只承载一条消息。
    let message = match state
        .stores
        .bots
        .create_message(DmMessage {
            id: Uuid::now_v7(),
            thread_id,
            from_bot_id: my.id,
            to_bot_id: peer.id,
            from_user_id: principal.user_id.clone(),
            kind,
            content: content.to_owned(),
            status: "delivered".to_owned(),
            created_at: String::new(),
            delivered_at: Some(now_rfc3339()),
        })
        .await
    {
        Ok(message) => message,
        Err(err) => {
            release_run(&state, thread_id, run_id, turn_id).await;
            return Err(err.into());
        }
    };
    release_run(&state, thread_id, run_id, turn_id).await;

    Ok(Json(json!({
        "message_id": message.id,
        "status": message.status,
        "contact_status": "accepted",
        "thread_id": thread_id,
    })))
}

/// `GET /api/v1/dm/sent?limit=`
pub async fn list_sent(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, BotError> {
    let messages = state
        .stores
        .bots
        .list_sent_messages(&principal.user_id, limit_of(query.limit))
        .await?;
    Ok(Json(json!({
        "messages": message_views(&state, &messages).await?,
    })))
}

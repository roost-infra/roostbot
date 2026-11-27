//! 自动化 HTTP 面（批次 07，13 条路由）。
//!
//! 形状约定：
//! - 列表统一 `{ items, next_cursor }`（时间戳 RFC 3339，UTC 毫秒）；
//! - 创建 201 + `Content-Location`；删除 204；手动触发 202；
//! - 错误走 [`crate::error::ApiError`] 的对象 detail，机器码见下方各构造器。
//!
//! **v1 只支持 `target_kind = "thread"`**：`bot` 目标要等批次 6，传 `bot` 明确
//! 回 400 `unsupported_target`（`hint` 写清"v1 只支持 thread"），而不是静默忽略。
//!
//! 触发不在请求线程里跑回合：只插执行记录 + `jobs`（`kind = automation_fire`），
//! 由 worker 消费。调度的权威在数据库（`next_run_at` + SKIP LOCKED）。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use roostbot_core::ThreadId;
use roostbot_store::{
    Automation, AutomationExecution, AutomationPatch, CronError, CronSchedule, Delivery,
    ExecutionStatus, NewAutomation, TargetKind,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, patch, post, put};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/automations", || get(list_automations)),
    route(Method::POST, "/api/v1/automations", || {
        post(create_automation)
    }),
    route(Method::GET, "/api/v1/automations/executions", || {
        get(list_user_executions)
    }),
    route(Method::GET, "/api/v1/automations/delivery-options", || {
        get(delivery_options)
    }),
    route(Method::PUT, "/api/v1/automations/delivery-default", || {
        put(set_delivery_default)
    }),
    route(
        Method::DELETE,
        "/api/v1/automations/{automation_id}",
        || delete(delete_automation),
    ),
    route(Method::PATCH, "/api/v1/automations/{automation_id}", || {
        patch(patch_automation)
    }),
    route(
        Method::GET,
        "/api/v1/automations/{automation_id}/executions",
        || get(list_executions),
    ),
    route(
        Method::POST,
        "/api/v1/automations/{automation_id}/pause",
        || post(pause_automation),
    ),
    route(
        Method::POST,
        "/api/v1/automations/{automation_id}/resume",
        || post(resume_automation),
    ),
    route(
        Method::POST,
        "/api/v1/automations/{automation_id}/trigger",
        || post(trigger_automation),
    ),
    route(
        Method::POST,
        "/api/v1/automations/{automation_id}/executions/{execution_id}/skip",
        || post(skip_execution),
    ),
    route(
        Method::POST,
        "/api/v1/automations/{automation_id}/executions/{execution_id}/dismiss",
        || post(dismiss_execution),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;

// ------------------------------------------------------------------- 错误

fn automation_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "automation_not_found" }))
}

fn execution_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "execution_not_found" }))
}

fn invalid_cron(err: &CronError) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_cron",
        "reason": err.to_string(),
        "hint": "支持 m h dom mon dow；字段可用 *、*/n、数字与逗号列表",
    }))
}

fn cron_never() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_cron",
        "reason": "cron 永远不会有下一次触发",
    }))
}

fn unsupported_target() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "unsupported_target",
        "hint": "v1 只支持 thread",
    }))
}

fn invalid_target_kind(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_target_kind",
        "value": value,
        "hint": "target_kind 只能是 thread（bot 见批次 6）",
    }))
}

fn invalid_target(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_target",
        "value": value,
        "hint": "target_id 必须是目标线程的 UUID",
    }))
}

fn invalid_prompt() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_prompt",
        "hint": "prompt 不能为空",
    }))
}

fn invalid_delivery(value: Option<&str>) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_delivery",
        "value": value,
        "hint": "v1 只支持 thread",
    }))
}

fn thread_not_found(thread_id: Uuid) -> ApiError {
    ApiError::not_found_with(json!({
        "code": "thread_not_found",
        "thread_id": thread_id,
    }))
}

fn thread_forbidden(thread_id: Uuid) -> ApiError {
    ApiError::forbidden_with(json!({
        "code": "automation_forbidden",
        "thread_id": thread_id,
        "hint": "目标线程不属于当前用户",
    }))
}

// ------------------------------------------------------------------- 解析

fn parse_automation_id(raw: &str) -> Result<Uuid, ApiError> {
    // 非法 UUID 与"查无此自动化"对客户端是同一件事，统一 404。
    Uuid::parse_str(raw).map_err(|_| automation_not_found())
}

fn parse_execution_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| execution_not_found())
}

fn parse_target_kind(raw: Option<&str>) -> Result<TargetKind, ApiError> {
    match raw.unwrap_or("thread") {
        "thread" => Ok(TargetKind::Thread),
        // 字段与白名单都留着，但 v1 的触发器只会发线程消息。
        "bot" => Err(unsupported_target()),
        other => Err(invalid_target_kind(other)),
    }
}

fn parse_target_id(raw: Option<&str>) -> Result<Uuid, ApiError> {
    let raw = raw.unwrap_or_default();
    Uuid::parse_str(raw).map_err(|_| invalid_target(raw))
}

fn parse_cron(raw: &str) -> Result<CronSchedule, ApiError> {
    CronSchedule::parse(raw).map_err(|err| invalid_cron(&err))
}

fn parse_delivery(raw: Option<&str>) -> Result<Delivery, ApiError> {
    match raw.unwrap_or(Delivery::Thread.as_str()) {
        "thread" => Ok(Delivery::Thread),
        other => Err(invalid_delivery(Some(other))),
    }
}

fn normalize_limit(limit: Option<u32>) -> usize {
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    usize::try_from(limit).unwrap_or(DEFAULT_LIMIT as usize)
}

// ------------------------------------------------------------------- 归属

/// 读一条自动化并校验归属。别人的自动化一律 404（不泄露存在性）。
async fn load_owned(
    state: &AppState,
    principal: &Principal,
    id: Uuid,
) -> Result<Automation, ApiError> {
    let automation = state
        .stores
        .automations
        .get(id)
        .await?
        .ok_or_else(automation_not_found)?;
    if automation.user_id != principal.user_id {
        return Err(automation_not_found());
    }
    Ok(automation)
}

/// 目标线程必须存在且属于当前用户——否则创建时能过、触发时才发现越权。
async fn ensure_thread_owner(
    state: &AppState,
    principal: &Principal,
    thread_id: Uuid,
) -> Result<(), ApiError> {
    let thread_id = ThreadId::from_uuid(thread_id);
    match state.stores.thread.owner(thread_id).await? {
        Some(owner) if owner == principal.user_id => Ok(()),
        Some(_) => Err(thread_forbidden(thread_id.as_uuid())),
        None => Err(thread_not_found(thread_id.as_uuid())),
    }
}

// ------------------------------------------------------------------- 请求体

#[derive(Debug, Default, Deserialize)]
pub struct CreateBody {
    /// 缺省按 thread（v1 唯一支持的目标）。
    #[serde(default)]
    pub target_kind: Option<String>,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub delivery: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PatchBody {
    /// 允许显式传 thread；传 bot 仍回 `unsupported_target`。
    #[serde(default)]
    pub target_kind: Option<String>,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub delivery: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DeliveryBody {
    #[serde(default)]
    pub delivery: Option<String>,
}

// ------------------------------------------------------------------- 端点

/// `GET /api/v1/automations`
pub async fn list_automations(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let items = state
        .stores
        .automations
        .list(&principal.user_id, normalize_limit(query.limit))
        .await?;
    // 前端读 `{automations}`；旧 `items` 保留（我们的 client 与既有测试在用）。
    Ok(Json(json!({
        "automations": items,
        "items": items,
        "next_cursor": null,
    })))
}

/// `POST /api/v1/automations`
pub async fn create_automation(
    State(state): State<AppState>,
    principal: Principal,
    body: Option<Json<CreateBody>>,
) -> Result<Response, ApiError> {
    let body = body.map_or_else(CreateBody::default, |Json(body)| body);

    let target_kind = parse_target_kind(body.target_kind.as_deref())?;
    let target_id = parse_target_id(body.target_id.as_deref())?;
    ensure_thread_owner(&state, &principal, target_id).await?;

    let cron = body.cron.unwrap_or_default();
    let schedule = parse_cron(cron.trim())?;
    let prompt = body.prompt.unwrap_or_default().trim().to_owned();
    if prompt.is_empty() {
        return Err(invalid_prompt());
    }
    // 没传时继承用户默认投递方式（首次为 thread）。
    let delivery = match body.delivery.as_deref() {
        Some(raw) => parse_delivery(Some(raw))?,
        None => {
            state
                .stores
                .automations
                .delivery_default(&principal.user_id)
                .await?
        }
    };
    let enabled = body.enabled.unwrap_or(true);
    let now = Utc::now();
    let next_run_at = if enabled {
        Some(schedule.next_after(now).ok_or_else(cron_never)?)
    } else {
        None
    };

    let automation = state
        .stores
        .automations
        .create(NewAutomation {
            id: Uuid::now_v7(),
            user_id: principal.user_id.clone(),
            target_kind,
            target_id,
            cron: cron.trim().to_owned(),
            prompt,
            delivery,
            enabled,
            next_run_at,
        })
        .await?;

    let location = format!("/api/v1/automations/{}", automation.id);
    let mut response = (StatusCode::CREATED, Json(automation)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `PATCH /api/v1/automations/{automation_id}`
pub async fn patch_automation(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    body: Option<Json<PatchBody>>,
) -> Result<Json<Automation>, ApiError> {
    let id = parse_automation_id(&raw)?;
    load_owned(&state, &principal, id).await?;
    let body = body.map_or_else(PatchBody::default, |Json(body)| body);

    // 即使只改 cron，也要先把新表达式校验掉；存储层会用它重算 next_run_at。
    if let Some(raw_kind) = body.target_kind.as_deref() {
        parse_target_kind(Some(raw_kind))?;
    }
    let target_id = match body.target_id.as_deref() {
        Some(raw) => {
            let target_id = parse_target_id(Some(raw))?;
            ensure_thread_owner(&state, &principal, target_id).await?;
            Some(target_id)
        }
        None => None,
    };
    if let Some(raw) = body.cron.as_deref() {
        parse_cron(raw.trim())?;
    }
    let prompt = body.prompt.map(|prompt| prompt.trim().to_owned());
    if prompt.as_deref().is_some_and(str::is_empty) {
        return Err(invalid_prompt());
    }
    let delivery = match body.delivery.as_deref() {
        Some(raw) => Some(parse_delivery(Some(raw))?),
        None => None,
    };

    let patch = AutomationPatch {
        cron: body.cron.map(|cron| cron.trim().to_owned()),
        prompt,
        target_id,
        delivery,
        enabled: body.enabled,
    };
    let automation = state
        .stores
        .automations
        .update(id, &principal.user_id, patch, Utc::now())
        .await?
        .ok_or_else(automation_not_found)?;
    Ok(Json(automation))
}

/// `DELETE /api/v1/automations/{automation_id}`
pub async fn delete_automation(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = parse_automation_id(&raw)?;
    let deleted = state
        .stores
        .automations
        .delete(id, &principal.user_id)
        .await?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(automation_not_found())
    }
}

/// `POST /api/v1/automations/{automation_id}/pause`
pub async fn pause_automation(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Automation>, ApiError> {
    set_enabled(state, principal, &raw, false).await
}

/// `POST /api/v1/automations/{automation_id}/resume`
pub async fn resume_automation(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Automation>, ApiError> {
    set_enabled(state, principal, &raw, true).await
}

async fn set_enabled(
    state: AppState,
    principal: Principal,
    raw: &str,
    enabled: bool,
) -> Result<Json<Automation>, ApiError> {
    let id = parse_automation_id(raw)?;
    let automation = state
        .stores
        .automations
        .set_enabled(id, &principal.user_id, enabled, Utc::now())
        .await?
        .ok_or_else(automation_not_found)?;
    Ok(Json(automation))
}

/// `POST /api/v1/automations/{automation_id}/trigger`
///
/// 202 + `Content-Location`：只写执行记录与 job，回合由 worker 起。
pub async fn trigger_automation(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_automation_id(&raw)?;
    load_owned(&state, &principal, id).await?;
    let execution = state.stores.automations.trigger(id, Utc::now()).await?;

    let location = format!("/api/v1/automations/{id}/executions/{}", execution.id);
    let mut response = (
        StatusCode::ACCEPTED,
        Json(json!({
            "automation_id": id,
            "execution_id": execution.id,
            "status": execution.status,
            "scheduled_for": execution.scheduled_for,
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/automations/{automation_id}/executions`
pub async fn list_executions(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_automation_id(&raw)?;
    load_owned(&state, &principal, id).await?;
    let items = state
        .stores
        .automations
        .list_executions(id, normalize_limit(query.limit))
        .await?;
    // 前端读 `{executions}`；旧 `items` 保留。
    Ok(Json(json!({
        "executions": items,
        "items": items,
        "next_cursor": null,
    })))
}

/// `GET /api/v1/automations/executions`
pub async fn list_user_executions(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let items = state
        .stores
        .automations
        .list_user_executions(&principal.user_id, normalize_limit(query.limit))
        .await?;
    Ok(Json(json!({
        "executions": items,
        "items": items,
        "next_cursor": null,
    })))
}

/// `POST .../executions/{execution_id}/skip`
pub async fn skip_execution(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_automation, raw_execution)): Path<(String, String)>,
) -> Result<Json<AutomationExecution>, ApiError> {
    resolve_execution(
        state,
        principal,
        &raw_automation,
        &raw_execution,
        ExecutionStatus::Skipped,
    )
    .await
}

/// `POST .../executions/{execution_id}/dismiss`
pub async fn dismiss_execution(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_automation, raw_execution)): Path<(String, String)>,
) -> Result<Json<AutomationExecution>, ApiError> {
    resolve_execution(
        state,
        principal,
        &raw_automation,
        &raw_execution,
        ExecutionStatus::Dismissed,
    )
    .await
}

async fn resolve_execution(
    state: AppState,
    principal: Principal,
    raw_automation: &str,
    raw_execution: &str,
    status: ExecutionStatus,
) -> Result<Json<AutomationExecution>, ApiError> {
    let automation_id = parse_automation_id(raw_automation)?;
    let execution_id = parse_execution_id(raw_execution)?;
    load_owned(&state, &principal, automation_id).await?;
    let execution = state
        .stores
        .automations
        .resolve_execution(automation_id, execution_id, status)
        .await?
        .ok_or_else(execution_not_found)?;
    Ok(Json(execution))
}

/// `GET /api/v1/automations/delivery-options`
///
/// 返回可用/不可用的投递方式与当前默认值。`bot` 明确标 `available: false`，
/// 让前端把入口置灰而不是发一个必然 400 的请求。
pub async fn delivery_options(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let default = state
        .stores
        .automations
        .delivery_default(&principal.user_id)
        .await?;
    Ok(Json(json!({
        "items": [
            {
                "id": "thread",
                "label": "发送到线程",
                "description": "到点把 prompt 发进目标线程",
                "available": true,
            },
            {
                "id": "bot",
                "label": "派活给 Bot",
                "description": "v1 未支持，等待批次 6",
                "available": false,
            }
        ],
        "default": default.as_str(),
    })))
}

/// `PUT /api/v1/automations/delivery-default`
pub async fn set_delivery_default(
    State(state): State<AppState>,
    principal: Principal,
    body: Option<Json<DeliveryBody>>,
) -> Result<Json<Value>, ApiError> {
    let body = body.map_or_else(DeliveryBody::default, |Json(body)| body);
    let delivery = parse_delivery(body.delivery.as_deref())?;
    state
        .stores
        .automations
        .set_delivery_default(&principal.user_id, delivery)
        .await?;
    Ok(Json(json!({ "delivery": delivery.as_str() })))
}

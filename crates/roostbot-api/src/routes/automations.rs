//! 自动化 HTTP 面（批次 07，13 条路由）。
//!
//! 形状对齐 dsalpha / 前端 `apps/web/src/types/automation.ts`：
//! - 创建 / 更新接受 `AutomationPayload`（`name/description/trigger_type/
//!   cron_expression/timezone/instruction/workspace_id/llm_model/bot_id/
//!   thread_strategy/max_failures/delivery_config/metadata`）；
//! - 响应是前端的 `Automation`（`automation_id/status/last_execution/...`）；
//! - 两个 list 是 `{automations,total}` / `{executions,has_more}`；
//! - `next_run_at` **由服务端**按 `cron_expression + timezone` 计算，客户端传的
//!   时间只在 `once` 上生效；
//! - `trigger_type='price'` 落库并校验 `trigger_config` 结构，运行由 B 批接管
//!   （响应里 `price_monitor_ready: false`）；`connector` 不做 → 400
//!   `unsupported_trigger`；
//! - `delivery_config.methods` 里非线程渠道 → 501 `delivery_unsupported`，
//!   不假装发出去了。
//!
//! 触发不在请求线程里跑回合：只插执行记录 + `jobs`（`kind = automation_fire`），
//! 由 worker 消费。调度的权威在数据库（`next_run_at` + SKIP LOCKED）。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use chrono::{DateTime, NaiveDateTime, Utc};
use roostbot_core::WorkspaceId;
use roostbot_store::{
    Automation, AutomationExecution, AutomationPatch, AutomationStatus, CronSchedule,
    NewAutomation, NextRunUpdate, ThreadStrategy, TriggerType, next_run_in_timezone,
    timezone_is_valid,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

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

fn invalid_cron(err: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_cron",
        "reason": err,
        "hint": "支持 m h dom mon dow；字段可用 *、*/n、数字与逗号列表",
    }))
}

fn cron_never() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_cron",
        "reason": "cron 永远不会有下一次触发",
    }))
}

fn invalid_timezone(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_timezone",
        "value": value,
        "hint": "timezone 必须是 IANA 时区名，如 America/New_York、Asia/Shanghai",
    }))
}

fn invalid_trigger_type(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_trigger_type",
        "value": value,
        "hint": "trigger_type 只能是 cron、once 或 price",
    }))
}

fn unsupported_trigger(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "unsupported_trigger",
        "value": value,
        "hint": "connected-app（connector）触发 v1 不做；可用 cron / once / price",
    }))
}

fn trigger_type_immutable(current: &str, requested: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "trigger_type_immutable",
        "current": current,
        "requested": requested,
        "hint": "触发类型创建后不可改；需要换类型请新建自动化",
    }))
}

fn invalid_trigger_config(reason: impl Into<String>) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_trigger_config",
        "reason": reason.into(),
        "hint": "price 的 trigger_config 形状见 PriceTriggerConfig",
    }))
}

fn invalid_instruction() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_instruction",
        "hint": "instruction 不能为空",
    }))
}

fn invalid_name() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_name",
        "hint": "name 不能为空",
    }))
}

fn invalid_max_failures() -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_max_failures",
        "hint": "max_failures 必须在 1–100 之间",
    }))
}

fn invalid_next_run_at(reason: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_next_run_at",
        "reason": reason,
        "hint": "once 的 next_run_at 必须是未来的 ISO 时间",
    }))
}

fn invalid_workspace(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_workspace",
        "value": value,
        "hint": "workspace_id 必须是当前用户的工作区",
    }))
}

fn invalid_bot(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_bot",
        "value": value,
        "hint": "bot_id 必须是当前用户在该工作区的 bot",
    }))
}

fn invalid_thread(value: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_thread",
        "value": value,
        "hint": "conversation_thread_id 必须是当前用户在该工作区的线程",
    }))
}

fn delivery_unsupported(value: &str) -> ApiError {
    ApiError::not_implemented_with(json!({
        "code": "delivery_unsupported",
        "method": value,
        "hint": "当前只支持 thread 投递；slack 等外部渠道未启用",
    }))
}

// ------------------------------------------------------------------- 解析

fn parse_automation_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| automation_not_found())
}

fn parse_execution_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| execution_not_found())
}

fn normalize_limit(limit: Option<u32>) -> usize {
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    usize::try_from(limit).unwrap_or(DEFAULT_LIMIT as usize)
}

fn trim_required(value: &str, error: ApiError) -> Result<String, ApiError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(error);
    }
    Ok(value.to_owned())
}

fn parse_trigger(value: Option<&str>) -> Result<TriggerType, ApiError> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some("connector") => Err(unsupported_trigger("connector")),
        Some("cron") | None => Ok(TriggerType::Cron),
        Some("once") => Ok(TriggerType::Once),
        Some("price") => Ok(TriggerType::Price),
        Some(other) => Err(invalid_trigger_type(other)),
    }
}

fn parse_thread_strategy(value: Option<&str>) -> Result<ThreadStrategy, ApiError> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some("new") | None => Ok(ThreadStrategy::New),
        Some("continue") => Ok(ThreadStrategy::Continue),
        Some(other) => Err(ApiError::bad_request_with(json!({
            "code": "invalid_thread_strategy",
            "value": other,
            "hint": "thread_strategy 只能是 new 或 continue",
        }))),
    }
}

fn parse_timezone(value: Option<&str>) -> Result<String, ApiError> {
    let timezone = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("UTC");
    if timezone_is_valid(timezone) {
        Ok(timezone.to_owned())
    } else {
        Err(invalid_timezone(timezone))
    }
}

fn parse_cron_expression(value: Option<&str>) -> Result<String, ApiError> {
    let raw = value.unwrap_or_default().trim();
    CronSchedule::parse(raw).map_err(|err| invalid_cron(&err.to_string()))?;
    Ok(raw.to_owned())
}

fn parse_run_at(raw: &str) -> Result<DateTime<Utc>, ApiError> {
    let raw = raw.trim();
    if let Ok(value) = DateTime::parse_from_rfc3339(raw) {
        return Ok(value.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(value) = NaiveDateTime::parse_from_str(raw, format) {
            return Ok(value.and_utc());
        }
    }
    Err(invalid_next_run_at("不是合法的 ISO 时间"))
}

fn validate_uuid(value: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(value).map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_id",
            "value": value,
            "hint": "必须是 UUID",
        }))
    })
}

fn normalize_delivery_config(value: Option<Value>) -> Result<Option<Value>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(object) = value.as_object() else {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_delivery_config",
            "hint": "delivery_config 必须是对象，如 {\"methods\":[\"thread\"]}",
        })));
    };
    let methods = match object.get("methods") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut methods = Vec::with_capacity(items.len());
            for item in items {
                let Some(method) = item.as_str() else {
                    return Err(ApiError::bad_request_with(json!({
                        "code": "invalid_delivery_config",
                        "hint": "delivery_config.methods 必须全是字符串",
                    })));
                };
                let method = method.trim();
                if method.is_empty() {
                    continue;
                }
                if method != "thread" {
                    return Err(delivery_unsupported(method));
                }
                methods.push(method.to_owned());
            }
            methods
        }
        Some(_) => {
            return Err(ApiError::bad_request_with(json!({
                "code": "invalid_delivery_config",
                "hint": "delivery_config.methods 必须是字符串数组",
            })));
        }
    };
    Ok(Some(json!({ "methods": methods })))
}

fn normalize_metadata(value: Option<Value>) -> Result<Option<Value>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value)),
        Some(_) => Err(ApiError::bad_request_with(json!({
            "code": "invalid_metadata",
            "hint": "metadata 必须是 JSON 对象",
        }))),
    }
}

/// 工作区归属：传了就必须是当前用户的；不传就落到 Home（执行时解析）。
async fn validate_workspace(
    state: &AppState,
    principal: &Principal,
    raw: Option<&str>,
) -> Result<Option<Uuid>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let workspace_id = validate_uuid(raw)?;
    let workspace = state
        .stores
        .workspace
        .get(WorkspaceId::from_uuid(workspace_id))
        .await?;
    match workspace {
        Some(workspace) if workspace.owner_id == principal.user_id => Ok(Some(workspace_id)),
        _ => Err(invalid_workspace(raw)),
    }
}

async fn validate_bot(
    state: &AppState,
    principal: &Principal,
    raw: Option<&str>,
    workspace_id: Option<Uuid>,
) -> Result<Option<Uuid>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let bot_id = validate_uuid(raw)?;
    let bot = state
        .stores
        .bots
        .bot_for_user(&principal.user_id, bot_id)
        .await?;
    let Some(bot) = bot else {
        return Err(invalid_bot(raw));
    };
    if let (Some(expected), Some(actual)) = (workspace_id, bot.workspace_id)
        && expected != actual
    {
        return Err(invalid_bot(raw));
    }
    Ok(Some(bot_id))
}

async fn validate_pinned_thread(
    state: &AppState,
    principal: &Principal,
    raw: &str,
    workspace_id: Option<Uuid>,
) -> Result<Uuid, ApiError> {
    let thread_id = validate_uuid(raw)?;
    let thread = state
        .stores
        .thread
        .load_thread(roostbot_core::ThreadId::from_uuid(thread_id))
        .await
        .map_err(|_| invalid_thread(raw))?;
    let Some(thread) = thread else {
        return Err(invalid_thread(raw));
    };
    let owner = state
        .stores
        .thread
        .owner(roostbot_core::ThreadId::from_uuid(thread_id))
        .await
        .map_err(|_| invalid_thread(raw))?;
    if owner.as_deref() != Some(principal.user_id.as_str())
        || workspace_id.is_some_and(|workspace_id| thread.workspace_id.as_uuid() != workspace_id)
    {
        return Err(invalid_thread(raw));
    }
    Ok(thread_id)
}

// ------------------------------------------------------------------- 请求体

#[derive(Debug, Default, Deserialize)]
pub struct CreateBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub trigger_type: Option<String>,
    #[serde(default)]
    pub cron_expression: Option<String>,
    /// 旧字段，兼容：等价于 `cron_expression`。
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub trigger_config: Option<Value>,
    #[serde(default)]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub instruction: Option<String>,
    /// 旧字段，兼容：等价于 `instruction`。
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub llm_model: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub thread_strategy: Option<String>,
    #[serde(default)]
    pub conversation_thread_id: Option<String>,
    /// 旧字段：v1 用 `target_id` 指向已有线程，等价于 continue + pin。
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub target_kind: Option<String>,
    #[serde(default)]
    pub max_failures: Option<u32>,
    #[serde(default)]
    pub delivery_config: Option<Value>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PatchBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub trigger_type: Option<String>,
    #[serde(default)]
    pub cron_expression: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub trigger_config: Option<Value>,
    #[serde(default)]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub instruction: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub llm_model: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub thread_strategy: Option<String>,
    #[serde(default)]
    pub conversation_thread_id: Option<String>,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub max_failures: Option<u32>,
    #[serde(default)]
    pub delivery_config: Option<Value>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    /// 前端会带，但当前不参与过滤。
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
}

// ------------------------------------------------------------------- 响应

fn execution_json(execution: &AutomationExecution) -> Value {
    json!({
        "automation_execution_id": execution.id,
        "execution_id": execution.id,
        "automation_id": execution.automation_id,
        "status": execution.status.as_str(),
        "conversation_thread_id": execution.conversation_thread_id,
        "scheduled_at": execution.scheduled_for,
        "scheduled_for": execution.scheduled_for,
        "started_at": execution.started_at,
        "completed_at": execution.completed_at,
        "error_message": execution.error_message,
        "skip_reason": execution.skip_reason,
        "failure_reason": execution.failure_reason,
        "delivery_result": execution.delivery_result,
        "created_at": execution.created_at,
        "excerpt": Value::Null,
        "dismissed_at": execution.dismissed_at,
        "trigger_kind": execution.trigger_kind.as_str(),
    })
}

fn automation_json(automation: &Automation, last_execution: Option<&AutomationExecution>) -> Value {
    let status = match last_execution.map(|execution| execution.status) {
        Some(roostbot_store::ExecutionStatus::Running) if automation.enabled => {
            AutomationStatus::Executing
        }
        _ => automation.status(),
    };
    json!({
        "automation_id": automation.id,
        "user_id": automation.user_id,
        "name": automation.name,
        "description": automation.description,
        "trigger_type": automation.trigger_type.as_str(),
        "cron_expression": automation.cron_expression,
        "timezone": automation.timezone,
        "trigger_config": automation.trigger_config,
        "next_run_at": automation.next_run_at,
        "last_run_at": automation.last_run_at,
        "instruction": automation.instruction,
        "workspace_id": automation.workspace_id,
        "llm_model": automation.llm_model,
        "thread_strategy": automation.thread_strategy.as_str(),
        "conversation_thread_id": automation.conversation_thread_id,
        "bot_id": automation.bot_id,
        "status": status.as_str(),
        "max_failures": automation.max_failures,
        "failure_count": automation.consecutive_failures,
        "disable_reason": automation.disable_reason,
        "delivery_config": automation.delivery_config,
        "metadata": automation.metadata,
        "created_at": automation.created_at,
        "updated_at": automation.updated_at,
        "last_execution": last_execution.map(execution_json),
        // B 批（价格监控）还没接运行时；前端不依赖，但别让调用方以为已启用。
        "price_monitor_ready": crate::automations::PRICE_MONITOR_READY,
    })
}

async fn automation_with_last(
    state: &AppState,
    automation: &Automation,
) -> Result<Value, ApiError> {
    let last = state
        .stores
        .automations
        .last_execution(automation.id)
        .await?;
    Ok(automation_json(automation, last.as_ref()))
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
    let mut automations = Vec::with_capacity(items.len());
    for automation in &items {
        automations.push(automation_with_last(&state, automation).await?);
    }
    Ok(Json(json!({
        "automations": automations,
        "total": items.len(),
    })))
}

/// `POST /api/v1/automations`
pub async fn create_automation(
    State(state): State<AppState>,
    principal: Principal,
    body: Option<Json<CreateBody>>,
) -> Result<Response, ApiError> {
    let body = body.map_or_else(CreateBody::default, |Json(body)| body);

    let name = body
        .name
        .as_deref()
        .map_or_else(|| "自动化".to_owned(), |name| name.trim().to_owned());
    let name = if name.is_empty() {
        return Err(invalid_name());
    } else {
        name
    };
    let instruction = trim_required(
        body.instruction
            .as_deref()
            .or(body.prompt.as_deref())
            .unwrap_or_default(),
        invalid_instruction(),
    )?;
    let raw_cron = body.cron_expression.as_deref().or(body.cron.as_deref());
    let trigger_type = parse_trigger(body.trigger_type.as_deref())?;
    let timezone = parse_timezone(body.timezone.as_deref())?;
    let cron_expression = match trigger_type {
        TriggerType::Cron => Some(parse_cron_expression(raw_cron)?),
        TriggerType::Once | TriggerType::Price => None,
    };
    let trigger_config = match trigger_type {
        TriggerType::Price => {
            let config = body.trigger_config.ok_or_else(|| {
                invalid_trigger_config("trigger_type='price' 必须带 trigger_config")
            })?;
            crate::automations::validate_price_trigger_config(&config)
                .map_err(invalid_trigger_config)?;
            Some(config)
        }
        TriggerType::Cron | TriggerType::Once => {
            if body.trigger_config.is_some() {
                return Err(invalid_trigger_config(
                    "trigger_config 只适用于 trigger_type='price'",
                ));
            }
            None
        }
    };

    let now = Utc::now();
    let next_run_at = match trigger_type {
        TriggerType::Cron => {
            let cron = cron_expression.as_deref().unwrap_or_default();
            Some(
                next_run_in_timezone(cron, &timezone, now)
                    .map_err(|err| invalid_cron(&err.to_string()))?
                    .ok_or_else(cron_never)?,
            )
        }
        TriggerType::Once => {
            let raw = body
                .next_run_at
                .as_deref()
                .ok_or_else(|| invalid_next_run_at("once 必须带 next_run_at"))?;
            let at = parse_run_at(raw)?;
            if at <= now {
                return Err(invalid_next_run_at("时间已经过了"));
            }
            Some(at)
        }
        TriggerType::Price => None,
    };

    let workspace_id = validate_workspace(&state, &principal, body.workspace_id.as_deref()).await?;
    let bot_id = validate_bot(&state, &principal, body.bot_id.as_deref(), workspace_id).await?;

    // 旧 payload：`target_id` 指向已有线程 = continue + pin。
    let legacy_pin = body
        .conversation_thread_id
        .as_deref()
        .or(body.target_id.as_deref());
    let strategy = if body.thread_strategy.is_none() && legacy_pin.is_some() {
        ThreadStrategy::Continue
    } else {
        parse_thread_strategy(body.thread_strategy.as_deref())?
    };
    let conversation_thread_id = match (strategy, legacy_pin) {
        (ThreadStrategy::Continue, Some(raw)) => {
            Some(validate_pinned_thread(&state, &principal, raw, workspace_id).await?)
        }
        _ => None,
    };

    let max_failures = body.max_failures.unwrap_or(3);
    if !(1..=100).contains(&max_failures) {
        return Err(invalid_max_failures());
    }
    let delivery_config = normalize_delivery_config(body.delivery_config)?;
    let metadata = normalize_metadata(body.metadata)?;

    let automation = state
        .stores
        .automations
        .create(NewAutomation {
            id: Uuid::now_v7(),
            user_id: principal.user_id.clone(),
            name,
            description: body.description,
            trigger_type,
            cron_expression,
            timezone,
            trigger_config,
            next_run_at,
            instruction,
            workspace_id,
            llm_model: body.llm_model,
            bot_id,
            thread_strategy: strategy,
            conversation_thread_id,
            enabled: true,
            max_failures,
            delivery_config,
            metadata,
        })
        .await?;

    let payload = automation_with_last(&state, &automation).await?;
    let location = format!("/api/v1/automations/{}", automation.id);
    let mut response = (StatusCode::CREATED, Json(payload)).into_response();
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
) -> Result<Json<Value>, ApiError> {
    let id = parse_automation_id(&raw)?;
    let current = load_owned(&state, &principal, id).await?;
    let body = body.map_or_else(PatchBody::default, |Json(body)| body);

    if let Some(requested) = body.trigger_type.as_deref()
        && requested != current.trigger_type.as_str()
    {
        return Err(trigger_type_immutable(
            current.trigger_type.as_str(),
            requested,
        ));
    }

    let name = match body.name {
        Some(name) => Some(trim_required(&name, invalid_name())?),
        None => None,
    };
    let instruction = match body.instruction.as_deref().or(body.prompt.as_deref()) {
        Some(value) => Some(trim_required(value, invalid_instruction())?),
        None => None,
    };
    let timezone = match body.timezone.as_deref() {
        Some(value) => Some(parse_timezone(Some(value))?),
        None => None,
    };

    let raw_cron = body.cron_expression.as_deref().or(body.cron.as_deref());
    let cron_expression = match current.trigger_type {
        TriggerType::Cron => match raw_cron {
            Some(raw) => Some(parse_cron_expression(Some(raw))?),
            None => None,
        },
        TriggerType::Once | TriggerType::Price => {
            if raw_cron.is_some() {
                return Err(invalid_cron("该触发类型没有 cron_expression"));
            }
            None
        }
    };

    let trigger_config = match body.trigger_config {
        Some(config) => match current.trigger_type {
            TriggerType::Price => {
                crate::automations::validate_price_trigger_config(&config)
                    .map_err(invalid_trigger_config)?;
                Some(config)
            }
            _ => {
                return Err(invalid_trigger_config(
                    "trigger_config 只适用于 trigger_type='price'",
                ));
            }
        },
        None => None,
    };

    let workspace_id = validate_workspace(&state, &principal, body.workspace_id.as_deref()).await?;
    let effective_workspace = workspace_id.or(current.workspace_id);
    let bot_id = validate_bot(
        &state,
        &principal,
        body.bot_id.as_deref(),
        effective_workspace,
    )
    .await?;

    let strategy = match body.thread_strategy.as_deref() {
        Some(raw) => Some(parse_thread_strategy(Some(raw))?),
        None => None,
    };
    let explicit_pin = body
        .conversation_thread_id
        .as_deref()
        .or(body.target_id.as_deref());
    let conversation_thread_id = match explicit_pin {
        Some(raw) => {
            Some(validate_pinned_thread(&state, &principal, raw, effective_workspace).await?)
        }
        None => None,
    };

    if let Some(max_failures) = body.max_failures
        && !(1..=100).contains(&max_failures)
    {
        return Err(invalid_max_failures());
    }
    let delivery_config = normalize_delivery_config(body.delivery_config)?;
    let metadata = normalize_metadata(body.metadata)?;

    // 下一次触发：cron 在表达式/时区变化时重算；once 只在显式给了时间时改。
    let next_run = match current.trigger_type {
        TriggerType::Cron => {
            if cron_expression.is_some() || timezone.is_some() {
                NextRunUpdate::Recompute
            } else {
                NextRunUpdate::Keep
            }
        }
        TriggerType::Once => match body.next_run_at.as_deref() {
            Some(raw) => {
                let at = parse_run_at(raw)?;
                if at <= Utc::now() {
                    return Err(invalid_next_run_at("时间已经过了"));
                }
                NextRunUpdate::Set(at)
            }
            None => NextRunUpdate::Keep,
        },
        TriggerType::Price => NextRunUpdate::Keep,
    };

    let automation = state
        .stores
        .automations
        .update(
            id,
            &principal.user_id,
            AutomationPatch {
                name,
                description: body.description,
                cron_expression,
                timezone,
                trigger_config,
                instruction,
                workspace_id,
                llm_model: body.llm_model,
                bot_id,
                thread_strategy: strategy,
                conversation_thread_id,
                max_failures: body.max_failures,
                delivery_config,
                metadata,
                enabled: None,
                next_run,
            },
            Utc::now(),
        )
        .await?
        .ok_or_else(automation_not_found)?;
    Ok(Json(automation_with_last(&state, &automation).await?))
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
) -> Result<Json<Value>, ApiError> {
    set_enabled(state, principal, &raw, false).await
}

/// `POST /api/v1/automations/{automation_id}/resume`
pub async fn resume_automation(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    set_enabled(state, principal, &raw, true).await
}

async fn set_enabled(
    state: AppState,
    principal: Principal,
    raw: &str,
    enabled: bool,
) -> Result<Json<Value>, ApiError> {
    let id = parse_automation_id(raw)?;
    let automation = state
        .stores
        .automations
        .set_enabled(id, &principal.user_id, enabled, Utc::now())
        .await?
        .ok_or_else(automation_not_found)?;
    Ok(Json(automation_with_last(&state, &automation).await?))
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
            "automation_execution_id": execution.id,
            "status": execution.status.as_str(),
            "scheduled_at": execution.scheduled_for,
            // price 的运行由 B 批接管；明确告诉调用方现在不会跑评估。
            "price_monitor_ready": crate::automations::PRICE_MONITOR_READY,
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
    let executions: Vec<Value> = items.iter().map(execution_json).collect();
    Ok(Json(json!({ "executions": executions, "has_more": false })))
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
    let mut automations = std::collections::HashMap::new();
    for execution in &items {
        if !automations.contains_key(&execution.automation_id)
            && let Some(automation) = state
                .stores
                .automations
                .get(execution.automation_id)
                .await?
        {
            automations.insert(automation.id, automation);
        }
    }
    let executions: Vec<Value> = items
        .iter()
        .map(|execution| {
            let mut value = execution_json(execution);
            if let Some(automation) = automations.get(&execution.automation_id) {
                value["automation_name"] = json!(automation.name);
                value["trigger_type"] = json!(automation.trigger_type.as_str());
                value["workspace_id"] = json!(automation.workspace_id);
            }
            value
        })
        .collect();
    Ok(Json(json!({ "executions": executions, "has_more": false })))
}

/// `POST .../executions/{execution_id}/skip`
pub async fn skip_execution(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_automation, raw_execution)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let automation_id = parse_automation_id(&raw_automation)?;
    let execution_id = parse_execution_id(&raw_execution)?;
    load_owned(&state, &principal, automation_id).await?;
    let execution = state
        .stores
        .automations
        .skip_execution(automation_id, execution_id, Utc::now())
        .await?
        .ok_or_else(execution_not_found)?;
    Ok(Json(execution_json(&execution)))
}

/// `POST .../executions/{execution_id}/dismiss`
///
/// 前端 `dismissRun` 读的是 `Automation`（用最新的 `last_execution` 刷新
/// Needs attention），所以这里回自动化而不是执行记录。
pub async fn dismiss_execution(
    State(state): State<AppState>,
    principal: Principal,
    Path((raw_automation, raw_execution)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let automation_id = parse_automation_id(&raw_automation)?;
    let execution_id = parse_execution_id(&raw_execution)?;
    load_owned(&state, &principal, automation_id).await?;
    state
        .stores
        .automations
        .dismiss_execution(automation_id, execution_id, Utc::now())
        .await?
        .ok_or_else(execution_not_found)?;
    let automation = load_owned(&state, &principal, automation_id).await?;
    Ok(Json(automation_with_last(&state, &automation).await?))
}

/// `GET /api/v1/automations/delivery-options`
///
/// 没有接任何消息服务，所以 `enabled: false`、`apps: {}`：前端据此把外部
/// 渠道置灰，而不是发一个必然 501 的保存。
pub async fn delivery_options(
    State(_state): State<AppState>,
    _principal: Principal,
    Query(_query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "enabled": false,
        "apps": {},
        "workspace_id": Value::Null,
    })))
}

/// `PUT /api/v1/automations/delivery-default`
///
/// 外部渠道未实现：明确 501，不写一个"看起来生效"的默认值。
pub async fn set_delivery_default(
    State(_state): State<AppState>,
    _principal: Principal,
    _body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    Err(delivery_unsupported("app-default"))
}

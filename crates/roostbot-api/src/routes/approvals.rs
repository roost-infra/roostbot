//! 审批（契约 `docs/contracts/approvals.md` §3/§4）。
//!
//! 三个端点：
//! - `GET  /api/v1/threads/{thread_id}/approvals?status=pending`（默认只回 pending）；
//! - `GET  /api/v1/approvals/{approval_id}`；
//! - `POST /api/v1/approvals/{approval_id}/answer`（approve / deny / approve_always）。
//!
//! ## 作答 = 结算 + **续跑**（终态中断语义）
//!
//! 审批不再是"阻塞等待的回合"：`ApprovalGate` 落 pending 后立刻
//! `Flow::Interrupt`，回合以 `Interrupted` 终态结束、不占任何槽。所以作答接口
//! **必须**负责把人叫回来的那一步：
//!
//! 1. CAS 结算审批行（`approve` / `approve_always` / `deny`），
//!    `approve_always` 额外写线程规则；
//! 2. 起一个**续跑回合**（`StartTurn::resume`，`prompt = None`）：引擎在模型
//!    循环之前执行/拒绝这次工具调用，落 `ToolCall` + `ToolResult` 成对 item，
//!    再让模型接着往下说；
//! 3. `202 Accepted` + `Content-Location: /api/v1/runs/{run_id}`——与发消息一致，
//!    前端订阅 `/threads/{id}/events?run_id=` 继续看。
//!
//! 错误全部走 [`crate::error::ApiError`] 的对象 detail，码与契约 §4 一一对应。
//! **幂等**：重复作答不是 500，而是 409 + 上一次的 `decision` / `decided_at`，
//! 前端据此把 UI 同步到最终状态。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use roostbot_agent::engine::ResumeCall;
use roostbot_agent::message::ToolCall;
use roostbot_core::{ItemId, RunId, ThreadId, TurnId};
use roostbot_protocol::item::{ActionKind, ItemKind, ItemStatus};
use roostbot_store::{Approval, ApprovalDecision, ApprovalStatus, ThreadEvent, rfc3339};
use roostbot_telemetry::RunSource;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{get, post};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/threads/{thread_id}/approvals", || {
        get(list_approvals)
    }),
    route(Method::GET, "/api/v1/approvals/{approval_id}", || {
        get(get_approval)
    }),
    route(
        Method::POST,
        "/api/v1/approvals/{approval_id}/answer",
        || post(answer_approval),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 审批响应体。是契约 §3 响应字段的**超集**：额外带回归属与时间戳，
/// 方便前端在没有线程上下文时直接渲染（加字段是兼容变更）。
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalView {
    pub id: Uuid,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub item_id: ItemId,
    pub tool: String,
    /// 动作分类（P1，迁移 0037）。
    pub action_kind: ActionKind,
    /// 真实 tool_call id（旧行为空）。
    pub tool_call_id: Option<String>,
    pub arguments: Value,
    pub risk: Option<String>,
    pub status: ApprovalStatus,
    pub decision: Option<String>,
    pub decision_message: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<String>,
    pub expires_at: String,
    pub created_at: String,
}

impl ApprovalView {
    fn of(approval: &Approval) -> Self {
        Self {
            id: approval.id,
            thread_id: approval.thread_id,
            run_id: approval.run_id,
            turn_id: approval.turn_id,
            item_id: approval.item_id,
            tool: approval.tool.clone(),
            action_kind: approval.action_kind,
            tool_call_id: approval.tool_call_id.clone(),
            arguments: approval.arguments.clone(),
            risk: approval.risk.clone(),
            status: approval.status,
            decision: approval.decision.clone(),
            decision_message: approval.decision_message.clone(),
            decided_by: approval.decided_by.clone(),
            decided_at: approval.decided_at.clone(),
            expires_at: approval.expires_at.clone(),
            created_at: approval.created_at.clone(),
        }
    }
}

/// `GET …/approvals` 的查询参数。目前只支持 `pending`（契约默认值）。
#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub status: Option<String>,
}

/// `POST …/answer` 的请求体。
///
/// `decision` 用字符串而不是枚举：非法值要回契约里的 400 `invalid_decision`，
/// 而不是 serde 的 422 文本（AGENTS.md：错误只有一个出口）。
#[derive(Debug, Default, Deserialize)]
pub struct AnswerBody {
    #[serde(default)]
    pub decision: Option<String>,
    /// 拒绝理由（≤500 字），落 `decision_message` 与 item 的 `message`。
    #[serde(default)]
    pub message: Option<String>,
    /// 旧字段名（契约早期版本叫 `reason`）；与 `message` 同义，保留兼容。
    #[serde(default)]
    pub reason: Option<String>,
}

/// 拒绝理由上限（字符数，不是字节）：超过按 400 拒绝，不截断——截断会让
/// 用户以为理由完整送达。
pub const MAX_DECISION_MESSAGE_CHARS: usize = 500;

// ------------------------------------------------------------- 错误（契约 §4）

fn approval_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "approval_not_found" }))
}

fn approval_forbidden() -> ApiError {
    ApiError::forbidden_with(json!({ "code": "approval_forbidden" }))
}

fn invalid_decision() -> ApiError {
    ApiError::bad_request_with(json!({ "code": "invalid_decision" }))
}

/// 两条 RFC3339 时间戳之间的秒数（`to - from`）。任一解析失败 / 负数 → `None`。
///
/// 审批的 `created_at` / `decided_at` / `expires_at` 都是 `rfc3339(Utc)`（毫秒、
/// 固定形状），直接相减是安全的；不用 `Utc::now()` 是为了让口径落在数据库事实
/// 上（HTTP 路径里的 now 会多算 handler 执行时间）。
#[allow(clippy::cast_precision_loss)] // 毫秒数在 f64 精确范围内（时长远小于 2^53）
fn elapsed_seconds(from: &str, to: &str) -> Option<f64> {
    let from = chrono::DateTime::parse_from_rfc3339(from).ok()?;
    let to = chrono::DateTime::parse_from_rfc3339(to).ok()?;
    let ms = (to - from).num_milliseconds();
    (ms >= 0).then_some(ms as f64 / 1_000.0)
}

/// 已作答审批的等待时长：`decided_at - created_at`。
fn approval_wait_seconds(approval: &Approval) -> Option<f64> {
    elapsed_seconds(&approval.created_at, approval.decided_at.as_deref()?)
}

/// 已作答：409 + 上一次的结论（幂等的关键，前端据此同步 UI）。
fn already_decided(approval: &Approval) -> ApiError {
    ApiError::conflict_with(json!({
        "code": "approval_already_decided",
        "decision": approval.decision.clone(),
        "decided_at": approval.decided_at.clone(),
    }))
}

/// 已超时：409 + 过期时间。
fn expired(approval: &Approval) -> ApiError {
    ApiError::conflict_with(json!({
        "code": "approval_expired",
        "expired_at": approval.decided_at.clone().unwrap_or_else(|| approval.expires_at.clone()),
    }))
}

/// 决定 CAS 输掉后，按**重读出来的最终状态**给确定的错误。
fn lost_race(approval: &Approval) -> ApiError {
    match approval.status {
        ApprovalStatus::Approved | ApprovalStatus::Denied => already_decided(approval),
        ApprovalStatus::Expired => expired(approval),
        ApprovalStatus::Pending => {
            if approval.expires_at <= rfc3339(Utc::now()) {
                expired(approval)
            } else {
                // 唯一另一种输法：别人刚答完、状态还没读回来。仍然给幂等语义。
                ApiError::conflict_with(json!({ "code": "approval_already_decided" }))
            }
        }
    }
}

/// 拒绝时回给模型的失败结果（`ToolResult.preview` 原样，不带失败前缀）。
///
/// 形状：`用户拒绝执行 write_file：<原因>`；没填原因时不留半句话。
#[must_use]
pub fn deny_preview(tool: &str, reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(reason) => format!("用户拒绝执行 {tool}：{reason}"),
        None => format!("用户拒绝执行 {tool}"),
    }
}

/// 把已结算的审批翻成续跑回合要补的那次工具调用。
///
/// `call_id` 取审批行的 `tool_call_id`（模型那次调用的**真实** id）：
/// 中断发生在任何 `ToolCallStarted` 之前，续跑回合物化的这一对
/// （`tool_call` + `tool_result`）用它，模型上下文里"我发起过这次调用"与历史
/// 就逐字对得上。旧行没有这个字段时回退到审批 id（与 P1 之前的行为一致）。
#[must_use]
pub fn resume_call(
    approval: &Approval,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> ResumeCall {
    let call = ToolCall {
        id: approval
            .tool_call_id
            .clone()
            .unwrap_or_else(|| approval.id.to_string()),
        name: approval.tool.clone(),
        args: approval.arguments.clone(),
    };
    match decision {
        ApprovalDecision::Deny => ResumeCall::deny(call, deny_preview(&approval.tool, reason)),
        ApprovalDecision::Approve | ApprovalDecision::ApproveAlways => ResumeCall::approve(call),
    }
}

/// 作答后把审批 item 同步成终态（同一个 item id 的 `ItemUpserted`）。
///
/// items 是历史真相：前端刷新后从历史重建卡片，读的是 item 的
/// `decision` / `message` / `tool_call_id`，不是 `GET /approvals` 的实时行。
/// 所以作答必须在起跑续跑回合**之前**把 item 落好，否则重放时卡片还是 pending。
///
/// 读完最近的 item 就够：审批 item 是本回合中断前最后写的几条之一。
/// 找不到（旧数据 / 被裁剪）时用审批行重建一条，形状与 `WireMapper` 同源。
async fn sync_decision_item(
    state: &AppState,
    approval: &Approval,
    decision: ApprovalDecision,
    message: Option<&str>,
) -> Result<(), ApiError> {
    const ITEM_WINDOW: usize = 64;
    let existing = state
        .stores
        .thread
        .load_tail(approval.thread_id, ITEM_WINDOW)
        .await?
        .items
        .into_iter()
        .find(|item| item.id == approval.item_id);

    let item = match existing {
        Some(mut item) => {
            if let ItemKind::ApprovalRequest {
                kind,
                reason,
                action,
                payload,
                tool_call_id,
                ..
            } = item.kind
            {
                item.kind = ItemKind::ApprovalRequest {
                    kind,
                    reason,
                    action,
                    payload,
                    decision: Some(decision.as_str().to_owned()),
                    message: message.map(ToOwned::to_owned),
                    tool_call_id: tool_call_id.or_else(|| approval.tool_call_id.clone()),
                };
            }
            item.status = ItemStatus::Completed;
            item
        }
        None => roostbot_protocol::item::Item {
            seq: None,
            id: approval.item_id,
            turn_id: approval.turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::ApprovalRequest {
                kind: approval.action_kind,
                reason: format!("需要确认 {}", approval.tool),
                action: approval.tool.clone(),
                payload: approval.arguments.clone(),
                decision: Some(decision.as_str().to_owned()),
                message: message.map(ToOwned::to_owned),
                tool_call_id: approval.tool_call_id.clone(),
            },
        },
    };
    state
        .stores
        .thread
        .append(
            approval.thread_id,
            ThreadEvent::ItemUpserted {
                // 归属原来的（被中断的）回合：seq 不变，历史顺序不变。
                run_id: approval.run_id,
                item,
            },
        )
        .await?;
    Ok(())
}

// ------------------------------------------------------------------- 归属

/// 审批必须属于当前用户所在的线程。
///
/// 线程不存在（审批行被级联删掉）按 404，别人的线程按 403（契约 §4）。
async fn ensure_owner(
    state: &AppState,
    approval: &Approval,
    principal: &Principal,
) -> Result<(), ApiError> {
    match state.stores.thread.owner(approval.thread_id).await? {
        Some(owner) if owner == principal.user_id => Ok(()),
        Some(_) => Err(approval_forbidden()),
        None => Err(approval_not_found()),
    }
}

fn parse_approval_id(raw: &str) -> Result<Uuid, ApiError> {
    // 非法 UUID 与"查无此审批"对客户端是同一件事，统一 404 approval_not_found。
    Uuid::parse_str(raw).map_err(|_| approval_not_found())
}

// ------------------------------------------------------------------- 端点

/// `GET /api/v1/threads/{thread_id}/approvals?status=pending`
pub async fn list_approvals(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw_thread): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let thread_id: ThreadId = raw_thread
        .parse()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))?;

    match state.stores.thread.owner(thread_id).await? {
        Some(owner) if owner == principal.user_id => {}
        Some(_) => return Err(approval_forbidden()),
        None => return Err(ApiError::NotFound("线程不存在".to_owned())),
    }

    // 契约只定义了 pending 列表；其它取值明确 400，而不是悄悄回全部。
    let status = query
        .status
        .as_deref()
        .unwrap_or(ApprovalStatus::Pending.as_str());
    if status != ApprovalStatus::Pending.as_str() {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_status",
            "status": status,
        })));
    }

    let approvals = state.stores.approval.list_pending(thread_id).await?;
    let items: Vec<ApprovalView> = approvals.iter().map(ApprovalView::of).collect();
    Ok(Json(json!({ "items": items, "next_cursor": null })))
}

/// `GET /api/v1/approvals/{approval_id}`
pub async fn get_approval(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<ApprovalView>, ApiError> {
    let id = parse_approval_id(&raw)?;
    let approval = state
        .stores
        .approval
        .get(id)
        .await?
        .ok_or_else(approval_not_found)?;
    ensure_owner(&state, &approval, &principal).await?;
    Ok(Json(ApprovalView::of(&approval)))
}

/// `POST /api/v1/approvals/{approval_id}/answer`
///
/// 202 + `Content-Location: /api/v1/runs/{run_id}`（续跑回合的 run）。
///
/// span：`approval.answer`（`http.request` 的子 span）带 `approval_id`；审批作答
/// 会串起"结算审批 → 起续跑回合"两次落库，按 id 查 trace 比按请求时间猜快。
#[tracing::instrument(
    name = "approval.answer",
    skip(state, principal, body, raw),
    fields(approval_id = tracing::field::Empty)
)]
pub async fn answer_approval(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    body: Option<Json<AnswerBody>>,
) -> Result<Response, ApiError> {
    let id = parse_approval_id(&raw)?;
    tracing::Span::current().record("approval_id", tracing::field::display(id));
    let approval = state
        .stores
        .approval
        .get(id)
        .await?
        .ok_or_else(approval_not_found)?;
    ensure_owner(&state, &approval, &principal).await?;

    let body = body.map_or_else(AnswerBody::default, |Json(body)| body);
    let decision = body
        .decision
        .as_deref()
        .and_then(ApprovalDecision::parse)
        .ok_or_else(invalid_decision)?;

    // 拒绝理由：`message` 是契约字段，`reason` 是旧名字（同义，保留兼容）。
    // 不猜语义：只去掉首尾空白；空串等于没填。超长按 400 拒绝（不截断）。
    let message = body
        .message
        .as_deref()
        .or(body.reason.as_deref())
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(ToOwned::to_owned);
    if let Some(message) = &message {
        if message.chars().count() > MAX_DECISION_MESSAGE_CHARS {
            return Err(ApiError::bad_request_with(json!({
                "code": "message_too_long",
                "max_chars": MAX_DECISION_MESSAGE_CHARS,
            })));
        }
        tracing::info!(%id, tool = %approval.tool, message, "审批作答附带理由");
    }

    // 先按读到的事实回确定的 409（已决/已过期），再尝试 CAS。
    match approval.status {
        ApprovalStatus::Approved | ApprovalStatus::Denied => {
            return Err(already_decided(&approval));
        }
        ApprovalStatus::Expired => return Err(expired(&approval)),
        ApprovalStatus::Pending => {}
    }
    // worker 每 30 秒清扫一次；在它跑到之前，时间戳本身就是权威。
    if approval.expires_at <= rfc3339(Utc::now()) {
        // 顺手把过期的落库，让紧接着的 GET 也能读到 expired。
        let _ = state.stores.approval.expire_overdue(Utc::now()).await;
        let refreshed = state.stores.approval.get(id).await?.unwrap_or(approval);
        // 超时等待（`approval_wait_seconds{decision="timeout"}`）：`expires_at - created_at`
        // 是"问出去多久后作废"的精确值；`decided_at` 是清扫/发现时间（最多多一轮
        // 30s sweep 的延迟），不拿它当时长。
        if let Some(seconds) = elapsed_seconds(&refreshed.created_at, &refreshed.expires_at) {
            state.telemetry.approval_wait("timeout", seconds);
        }
        return Err(expired(&refreshed));
    }

    let won = state
        .stores
        .approval
        .decide(id, decision, &principal.user_id, message.as_deref())
        .await?;
    if !won {
        let current = state
            .stores
            .approval
            .get(id)
            .await?
            .ok_or_else(approval_not_found)?;
        return Err(lost_race(&current));
    }

    if decision == ApprovalDecision::ApproveAlways {
        // 本线程该工具之后不再询问（broker 的 `is_preapproved` 会短路）。
        state
            .stores
            .approval
            .add_rule(approval.thread_id, &approval.tool, &principal.user_id)
            .await?;
    }

    let updated = state
        .stores
        .approval
        .get(id)
        .await?
        .ok_or_else(approval_not_found)?;

    // 审批等待时长（§3 `approval_wait_seconds{decision}`）：`decided_at - created_at`
    // 是两条数据库时间戳，与"用户从看到审批到点击"的墙钟一致。`approve_always`
    // 与 `approve` 同档（对用户都是"同意"）。`timeout` 只在超时分支记（见上）。
    if let Some(seconds) = approval_wait_seconds(&updated) {
        let decision_label = if decision == ApprovalDecision::Deny {
            "deny"
        } else {
            "approve"
        };
        state.telemetry.approval_wait(decision_label, seconds);
    }

    // 历史真相：先把审批 item 同步成终态，再起续跑回合。
    sync_decision_item(&state, &updated, decision, message.as_deref()).await?;

    // ---- 续跑：起一个**没有用户消息**的新回合，先把这次工具调用结算掉 ----
    //
    // 顺序不能反：审批必须先结算（CAS 已赢），续跑回合才允许开始；否则用户
    // 可能看到工具已经跑过、但审批行还是 pending。
    //
    // 起跑失败（线程被别的回合占着、模型不可用…）直接回错误：**不产生悬挂**——
    // 工具结果由续跑回合自己落 item，没起跑就没有半对，历史里不会留下
    // `assistant.tool_calls` 后面没有 `tool` 的坏形状。
    let started = crate::turn::start_turn_with_source(
        &state,
        crate::turn::StartTurn::resume(
            updated.thread_id,
            principal.user_id.clone(),
            resume_call(&updated, decision, message.as_deref()),
        ),
        RunSource::Approval,
    )
    .await?;

    let mut payload = serde_json::to_value(ApprovalView::of(&updated))
        .map_err(|err| ApiError::Internal(format!("审批响应序列化失败: {err}")))?;
    payload["run_id"] = json!(started.run_id.to_string());
    payload["turn_id"] = json!(started.turn_id.to_string());

    let mut response = (StatusCode::ACCEPTED, Json(payload)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        axum::http::HeaderValue::from_str(&format!("/api/v1/runs/{}", started.run_id))
            .expect("location 是合法头值"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::TimeDelta;
    use roostbot_agent::model::{Model, ModelResponse};
    use roostbot_core::{Env, Settings, Usage};
    use roostbot_protocol::Thread;
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_store::{HistoryProjection, NewApproval, ProjectionPolicy};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::auth::Principal;
    use crate::catalog::{FixedModelFactory, ModelCatalog};

    const USER: &str = "user-alice";
    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"}
      },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-approvals-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state(model: Arc<dyn Model>) -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build()
    }

    fn text(text: &str) -> ModelResponse {
        ModelResponse {
            text: Some(text.to_owned()),
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    async fn fixture(model: Arc<dyn Model>) -> (AppState, Principal, ThreadId) {
        let state = state(model);
        let principal = Principal {
            user_id: USER.to_owned(),
        };
        let workspace = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(
                &state,
                &principal.user_id,
            ))
            .await
            .expect("建 home");
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings {
                        model: Some("echo".to_owned()),
                        ..ThreadSettings::default()
                    },
                    updated_at: String::new(),
                },
                &principal.user_id,
            )
            .await
            .expect("建线程");
        (state, principal, thread_id)
    }

    /// 种一条 pending 审批（形状与 `ApprovalGate` 落的一致：item id = 审批 id）。
    async fn seed(
        state: &AppState,
        thread_id: ThreadId,
        tool: &str,
        tool_call_id: &str,
        expires_in_secs: i64,
    ) -> (Uuid, ItemId) {
        let id = Uuid::now_v7();
        let item_id = ItemId::from_uuid(id);
        state
            .stores
            .approval
            .create_pending(NewApproval {
                id,
                thread_id,
                run_id: RunId::now(),
                turn_id: TurnId::now(),
                item_id,
                tool: tool.to_owned(),
                action_kind: ActionKind::ToolApproval,
                tool_call_id: Some(tool_call_id.to_owned()),
                arguments: json!({"path": "/tmp/outside.md"}),
                risk: None,
                expires_at: Utc::now() + TimeDelta::seconds(expires_in_secs),
            })
            .await
            .expect("建待决审批");
        (id, item_id)
    }

    async fn answer(
        state: &AppState,
        principal: &Principal,
        id: Uuid,
        decision: &str,
        message: Option<&str>,
    ) -> Result<Response, ApiError> {
        answer_approval(
            State(state.clone()),
            principal.clone(),
            Path(id.to_string()),
            Some(Json(AnswerBody {
                decision: Some(decision.to_owned()),
                message: message.map(ToOwned::to_owned),
                reason: None,
            })),
        )
        .await
    }

    /// 等线程上的回合跑完（续跑是后台任务）。
    async fn wait_turn_done(state: &AppState, thread_id: ThreadId) {
        for _ in 0..600 {
            let stored = state.stores.thread.load(thread_id).await.expect("读线程");
            if stored
                .turns
                .last()
                .is_none_or(|turn| turn.status != roostbot_protocol::TurnStatus::Running)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("续跑回合 6s 内没有结束");
    }

    async fn items(state: &AppState, thread_id: ThreadId) -> Vec<roostbot_protocol::item::Item> {
        state
            .stores
            .thread
            .load(thread_id)
            .await
            .expect("读线程")
            .items
    }

    /// 7 + 9 + 12：批量审批逐个作答；A 续跑后 B 仍 pending；
    /// 续跑用的 `tool_call_id` 是模型的**真实** id，历史成对。
    #[tokio::test]
    async fn answering_one_of_two_approvals_resumes_with_the_real_tool_call_id() {
        let model = Arc::new(roostbot_agent::model::ScriptedModel::new(vec![
            text("A 处理完了"),
            text("B 也处理完了"),
        ]));
        let (state, principal, thread_id) = fixture(model).await;
        let (a, _) = seed(&state, thread_id, "publish_artifact", "call_00_A", 60).await;
        let (b, _) = seed(&state, thread_id, "publish_artifact", "call_00_B", 60).await;

        let response = answer(&state, &principal, a, "approve", None)
            .await
            .expect("第一个作答应被接受");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_turn_done(&state, thread_id).await;

        let stored_a = state.stores.approval.get(a).await.unwrap().unwrap();
        assert_eq!(stored_a.status, ApprovalStatus::Approved);
        let stored_b = state.stores.approval.get(b).await.unwrap().unwrap();
        assert_eq!(
            stored_b.status,
            ApprovalStatus::Pending,
            "答 A 不能顺带结算 B"
        );

        let stored_items = items(&state, thread_id).await;
        let calls: Vec<&roostbot_protocol::item::Item> = stored_items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::ToolCall { .. }))
            .collect();
        assert!(
            calls.iter().any(|item| matches!(
                &item.kind,
                ItemKind::ToolCall { call_id, .. } if call_id == "call_00_A"
            )),
            "续跑必须用真实 tool_call id（不是审批 id）"
        );
        // 历史不变量：每个 tool_call 都有同 id 的 tool_result。
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        let projected = HistoryProjection::project(&stored.items, &ProjectionPolicy::default());
        let call_ids: Vec<&str> = projected
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .map(|call| call.id.as_str())
            .collect();
        for call_id in call_ids {
            assert!(
                projected.iter().any(|message| {
                    message.role == roostbot_agent::message::Role::Tool
                        && message.tool_call_id.as_deref() == Some(call_id)
                }),
                "{call_id} 没有对应的 tool 消息（悬挂的 tool_call）"
            );
        }

        // B 还能作答：deny + message（8 + 16）。
        let response = answer(&state, &principal, b, "deny", Some("这个制品还没准备好"))
            .await
            .expect("B 仍可作答");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_turn_done(&state, thread_id).await;

        let stored_b = state.stores.approval.get(b).await.unwrap().unwrap();
        assert_eq!(stored_b.status, ApprovalStatus::Denied);
        assert_eq!(
            stored_b.decision_message.as_deref(),
            Some("这个制品还没准备好"),
            "审计字段终态保留"
        );

        let stored_items = items(&state, thread_id).await;
        let preview = stored_items.iter().find_map(|item| match &item.kind {
            ItemKind::ToolResult {
                call_id, preview, ..
            } if call_id == "call_00_B" => Some(preview.clone()),
            _ => None,
        });
        assert_eq!(
            preview.as_deref(),
            Some("用户拒绝执行 publish_artifact：这个制品还没准备好"),
            "拒绝文案 = 用户拒绝执行 {{action}}：{{message}}"
        );
        // item 的 decision/message 同步（历史真相）。
        let approval_item = stored_items
            .iter()
            .find(|item| item.id.as_uuid() == b)
            .expect("审批 item 已同步");
        assert!(matches!(
            &approval_item.kind,
            ItemKind::ApprovalRequest {
                decision: Some(decision),
                message: Some(message),
                tool_call_id: Some(tool_call_id),
                ..
            } if decision == "deny"
                && message == "这个制品还没准备好"
                && tool_call_id == "call_00_B"
        ));
    }

    /// 10：超时后作答 → 409 `approval_expired`。
    #[tokio::test]
    async fn answering_an_expired_approval_is_409() {
        let (state, principal, thread_id) =
            fixture(Arc::new(roostbot_agent::model::ScriptedModel::new(vec![]))).await;
        let (id, _) = seed(&state, thread_id, "publish_artifact", "call_00_T", -5).await;
        let err = answer(&state, &principal, id, "approve", None)
            .await
            .expect_err("过期作答必须失败");
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.detail_json()["code"], "approval_expired");
    }

    /// 15：`approve_always` 仍写线程级规则，后续同工具走短路（不再弹卡）。
    #[tokio::test]
    async fn approve_always_writes_the_thread_rule() {
        let (state, principal, thread_id) =
            fixture(Arc::new(roostbot_agent::model::ScriptedModel::new(vec![
                text("以后都行"),
            ])))
            .await;
        let (id, _) = seed(&state, thread_id, "publish_artifact", "call_00_AL", 60).await;
        answer(&state, &principal, id, "approve_always", None)
            .await
            .expect("approve_always 应被接受");
        wait_turn_done(&state, thread_id).await;

        assert!(
            state
                .stores
                .approval
                .has_rule(thread_id, "publish_artifact")
                .await
                .unwrap(),
            "approve_always 必须落线程规则"
        );
        let broker = crate::approval_broker::DbApprovalBroker::new(
            state.stores.approval.clone(),
            thread_id,
            RunId::now(),
            TurnId::now(),
            Duration::from_secs(1),
        );
        assert!(
            roostbot_agent::approval::ApprovalBroker::is_preapproved(&broker, "publish_artifact")
                .await,
            "规则命中 = 后续同工具不再弹卡"
        );
    }

    /// 11：中断回合之后没有在跑的 run → `/cancel` 200 `no_active_run`（幂等）。
    #[tokio::test]
    async fn cancel_after_an_interrupted_turn_is_no_active_run() {
        let (state, principal, thread_id) =
            fixture(Arc::new(roostbot_agent::model::ScriptedModel::new(vec![
                text("算了"),
            ])))
            .await;
        let (id, _) = seed(&state, thread_id, "publish_artifact", "call_00_C", 60).await;
        answer(&state, &principal, id, "approve", None)
            .await
            .expect("作答");
        wait_turn_done(&state, thread_id).await;

        let response = crate::routes::thread_lifecycle::cancel_thread(
            State(state.clone()),
            principal,
            Path(thread_id.to_string()),
            Query(crate::routes::thread_lifecycle::CancelQuery::default()),
        )
        .await
        .expect("取消是幂等的 200");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("读 body");
        let json: Value = serde_json::from_slice(&body).expect("JSON body");
        assert_eq!(json["cancelled"], false);
        assert_eq!(json["state"], "no_active_run");
    }

    /// `approval_wait_seconds` 的口径：`decided_at - created_at`，负数/坏时间 → `None`。
    ///
    /// 指标是直方图，不是账本：这里只验证"能从两条 DB 时间戳算出秒数"，且
    /// 解析失败不 panic（不把坏数据变成 500）。
    #[test]
    fn wait_seconds_come_from_db_timestamps() {
        assert_eq!(
            elapsed_seconds("2026-01-01T00:00:00.000Z", "2026-01-01T00:00:12.500Z"),
            Some(12.5)
        );
        assert_eq!(
            elapsed_seconds("2026-01-01T00:00:12.000Z", "2026-01-01T00:00:00.000Z"),
            None,
            "负等待不观测"
        );
        assert_eq!(
            elapsed_seconds("not-a-time", "2026-01-01T00:00:01.000Z"),
            None
        );
        assert_eq!(elapsed_seconds("2026-01-01T00:00:00.000Z", "bad"), None);

        let mut approval = Approval {
            id: Uuid::now_v7(),
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            turn_id: TurnId::now(),
            item_id: ItemId::now(),
            tool: "run_command".to_owned(),
            action_kind: ActionKind::ToolApproval,
            tool_call_id: None,
            arguments: Value::Null,
            risk: None,
            status: ApprovalStatus::Pending,
            decision: None,
            decision_message: None,
            decided_by: None,
            decided_at: None,
            expires_at: "2026-01-01T00:05:00.000Z".to_owned(),
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            attempt_id: None,
        };
        assert_eq!(
            approval_wait_seconds(&approval),
            None,
            "还没作答 = 没有等待时长"
        );
        approval.decided_at = Some("2026-01-01T00:00:42.000Z".to_owned());
        assert_eq!(approval_wait_seconds(&approval), Some(42.0));
    }

    /// 退出：`/answer` 起跑失败不该留下"审批已结算但工具没结果"的悬挂。
    #[tokio::test]
    async fn answer_rejects_a_missing_approval() {
        let (state, principal, _) =
            fixture(Arc::new(roostbot_agent::model::ScriptedModel::new(vec![]))).await;
        let err = answer(&state, &principal, Uuid::now_v7(), "approve", None)
            .await
            .expect_err("不存在的审批 404");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        assert_eq!(err.detail_json()["code"], "approval_not_found");
    }
}

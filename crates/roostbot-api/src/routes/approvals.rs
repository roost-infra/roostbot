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
use roostbot_store::{Approval, ApprovalDecision, ApprovalStatus, rfc3339};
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
    pub arguments: Value,
    pub risk: Option<String>,
    pub status: ApprovalStatus,
    pub decision: Option<String>,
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
            arguments: approval.arguments.clone(),
            risk: approval.risk.clone(),
            status: approval.status,
            decision: approval.decision.clone(),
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
    #[serde(default)]
    pub reason: Option<String>,
}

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
/// `call_id` 用**审批 id**：中断发生在任何 `ToolCallStarted` 之前，模型那次
/// `tool_call.id` 从未进过 items，所以这里物化的这一对（`tool_call` + `tool_result`）
/// 只要自洽即可；用审批 id 还让前端能把卡片、tool_call 与作答接口对齐。
/// 模型原来那个 id 在中断 payload 的 `call_id` 里（诊断用，不进历史）。
#[must_use]
pub fn resume_call(
    approval: &Approval,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> ResumeCall {
    let call = ToolCall {
        id: approval.id.to_string(),
        name: approval.tool.clone(),
        args: approval.arguments.clone(),
    };
    match decision {
        ApprovalDecision::Deny => ResumeCall::deny(call, deny_preview(&approval.tool, reason)),
        ApprovalDecision::Approve | ApprovalDecision::ApproveAlways => ResumeCall::approve(call),
    }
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
pub async fn answer_approval(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    body: Option<Json<AnswerBody>>,
) -> Result<Response, ApiError> {
    let id = parse_approval_id(&raw)?;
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

    // 拒绝原因：不落审批行（§2 的表没有该列），但**会进工具结果**——
    // 模型看到的拒绝理由必须与用户填的一致，否则它只能瞎猜为什么被拒。
    let reason = body
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(ToOwned::to_owned);
    if let Some(reason) = &reason {
        tracing::info!(%id, tool = %approval.tool, reason, "审批作答附带原因");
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
        return Err(expired(&refreshed));
    }

    let won = state
        .stores
        .approval
        .decide(id, decision, &principal.user_id)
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
            resume_call(&updated, decision, reason.as_deref()),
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

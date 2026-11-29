//! `hitl_response`：前端**问题卡**的作答通道（issue #189，`ask_user`）。
//!
//! 为什么不复用 `POST /api/v1/approvals/{id}/answer`：同名问题卡在
//! `apps/web` 里不走向那个接口。`session/interrupts/useInterruptAnswers.ts` 的
//! `handleAnswerQuestion` 把答案交给 `answerBoard`，凑齐本轮所有中断后走
//! `sendHitlResponse` → `POST /api/v1/threads/{id}/messages`，body 里带
//! `hitl_response`（形状见 `apps/web/src/types/api.ts` 的 `HitlResponseBody`）：
//!
//! ```json
//! { "<interrupt_id>": { "decisions": [ { "type": "approve", "message": "答案" } ] } }
//! ```
//!
//! `interrupt_id` 就是 `approval_request` item 的 id = 审批 id（`roostbot-wire`
//! 的不变量），所以这条通道只是"批量版的审批作答"：状态机、CAS、409 语序、
//! item 同步全部复用 [`crate::routes::approvals`] 的结算逻辑，区别只有两点：
//!
//! 1. 一次请求可以把**多个**中断的作答合成**一个**续跑回合（前端就是这么发的）；
//! 2. 答案正文进历史（`User answered: …`），由 `resume_call` 的提问分支产出。
//!
//! 拒绝的 `type` 是 `reject`（`handleSkipQuestion`），语义 = 用户跳过了这个问题。

use std::collections::BTreeMap;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_agent::engine::ResumeCall;
use roostbot_core::ThreadId;
use roostbot_store::ApprovalDecision;
use roostbot_telemetry::RunSource;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::approvals::{decide_and_settle, normalize_message, resume_call};
use crate::state::AppState;

/// 一条作答（前端 `HitlDecisionBody`）。
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct HitlDecision {
    /// `approve` / `reject`。其它值一律 400。
    #[serde(default, rename = "type")]
    pub kind: String,
    /// 用户填的正文（问题卡就是答案本身）。
    #[serde(default)]
    pub message: Option<String>,
}

/// 一个中断的作答（前端 `HitlResumeEntry`）。
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct HitlResumeEntry {
    /// 按中断里 action request 的顺序排位（问题卡只有一条）。
    #[serde(default)]
    pub decisions: Vec<HitlDecision>,
    /// keyed 动作（订单）的按 attempt 作答；v1 不处理，保留字段以便宽容解析。
    #[serde(default)]
    pub order_decisions: Option<BTreeMap<String, HitlDecision>>,
}

/// 整个 `hitl_response` 字段（前端 `HitlResponseBody`）：中断 id → 作答。
pub type HitlResponse = BTreeMap<String, HitlResumeEntry>;

/// 处理一次 `hitl_response`：结算每个中断的审批行，然后**一个**续跑回合。
///
/// 返回 202 + `Content-Location: /api/v1/runs/{run_id}`（与发消息 / 审批作答一致）。
pub async fn answer(
    state: &AppState,
    principal: &Principal,
    thread_id: ThreadId,
    response: HitlResponse,
) -> Result<Response, ApiError> {
    if response.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "empty_hitl_response",
        })));
    }

    // 两段式，顺序不能反：
    // 1. **先**把整批校验完（id / 归属 / 决定 / 答案长度），一条不合法就在任何
    //    结算之前失败——否则前半批已经进了终态，前端重试会撞
    //    `approval_already_decided`，这一批就再也答不完了；
    // 2. 再逐条结算（CAS），然后才起续跑回合。
    //
    // 校验与结算之间仍有竞态（另一个请求可能抢先结算某条），那是 CAS 的职责：
    // 输掉的那条按 409 语序报出来，与 `/approvals/{id}/answer` 同一口径。
    let mut pending: Vec<(roostbot_store::Approval, ApprovalDecision, Option<String>)> =
        Vec::with_capacity(response.len());
    for (interrupt_id, entry) in &response {
        let id = uuid::Uuid::parse_str(interrupt_id.trim()).map_err(|_| {
            ApiError::not_found_with(
                json!({ "code": "approval_not_found", "approval_id": interrupt_id }),
            )
        })?;
        let approval = state.stores.approval.get(id).await?.ok_or_else(|| {
            ApiError::not_found_with(json!({
                "code": "approval_not_found",
                "approval_id": interrupt_id,
            }))
        })?;
        // 作答必须落在**这条线程**上：中断 id 猜对了也不能跨线程作答。
        if approval.thread_id != thread_id {
            return Err(ApiError::forbidden_with(json!({
                "code": "approval_forbidden",
                "approval_id": interrupt_id,
                "thread_id": thread_id.to_string(),
            })));
        }
        let decision = entry.decisions.first().map_or_else(
            || {
                Err(ApiError::bad_request_with(json!({
                    "code": "invalid_decision",
                    "approval_id": interrupt_id,
                    "message": "decisions 不能为空",
                })))
            },
            |decision| parse_decision(&decision.kind, interrupt_id),
        )?;
        // 与 `/approvals/{id}/answer` 共用同一份规范化与长度校验：同一条答案
        // 从哪个入口进来都必须得到同样的 `message_too_long` / 收纳口径。
        let message = normalize_message(
            entry
                .decisions
                .first()
                .and_then(|decision| decision.message.as_deref()),
        )?;
        pending.push((approval, decision, message));
    }

    let mut calls: Vec<ResumeCall> = Vec::with_capacity(pending.len());
    for (approval, decision, message) in pending {
        let settled =
            decide_and_settle(state, principal, approval, decision, message.as_deref()).await?;
        calls.push(resume_call(&settled, decision, message.as_deref()));
    }

    let started = crate::turn::start_turn_with_source(
        state,
        crate::turn::StartTurn::resume_with(thread_id, principal.user_id.clone(), calls),
        RunSource::Approval,
    )
    .await?;

    let mut response = (
        StatusCode::ACCEPTED,
        axum::Json(json!({
            "run_id": started.run_id.to_string(),
            "turn_id": started.turn_id.to_string(),
            "thread_id": thread_id.to_string(),
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        axum::http::HeaderValue::from_str(&format!("/api/v1/runs/{}", started.run_id))
            .expect("location 是合法头值"),
    );
    Ok(response)
}

/// 前端 `decisions[].type` → 审批决定。只认两个值（与 `handleSkipQuestion` 的
/// `reject` 对齐）；`approve_always` 不在问题卡的词汇里，出现即 400。
fn parse_decision(kind: &str, interrupt_id: &str) -> Result<ApprovalDecision, ApiError> {
    match kind.trim() {
        "approve" => Ok(ApprovalDecision::Approve),
        "reject" | "deny" => Ok(ApprovalDecision::Deny),
        other => Err(ApiError::bad_request_with(json!({
            "code": "invalid_decision",
            "approval_id": interrupt_id,
            "decision": other,
            "allowed": ["approve", "reject"],
        }))),
    }
}

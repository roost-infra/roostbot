//! #231：回合结束时的 Console release / subagent charge 与 settle_pending 落库。
//!
//! Console 不可达时**不丢账单**：把请求原样写进 `run_settlements`，worker 用同一个
//! 幂等键重试。分类与落库方式见 [`roostbot_billing::RetryClass`]。
//!
//! 本模块只在 `AppState::billing` 有值（部署配置了 Console）时生效：
//! 未配置账单的部署不应因为一次网络调用而改变回合收尾语义。

use chrono::{TimeDelta, Utc};
use roostbot_billing::{
    ChargeRequest, RetryClass, RunReleaseRequest, classify_error, run_release_key,
    subagent_charge_key,
};
use roostbot_core::{RunId, Usage};
use roostbot_db::{NewRunSettlement, RunSettlementRepo, SettlementStatus};
use serde_json::{Value, json};

use crate::state::AppState;

/// 第一次把失败请求放进队列后多久重试。worker 之后的退避从 5s 指数增长。
const INITIAL_SETTLEMENT_BACKOFF: TimeDelta = TimeDelta::seconds(30);

/// 回合终态后结算模型用量。
///
/// - 成功：只记日志 / 指标（Console 是账本，本地不存成功副本）；
/// - 可重试失败（网络 / 5xx / 401/402/403/404）：落 `run_settlements` pending；
/// - 409：Console 已结算，按 settled 留一行（不再重试、不重复扣）；
/// - 其余 4xx：settled + error（重试没有意义，但仍留痕）。
///
/// `usage.estimated` 明确不能用于计费（`roostbot_core::Usage` 的约定），
/// 这种情况直接跳过而不是把估算值推给 Console。
pub async fn release_run_usage(state: &AppState, user_id: &str, run_id: RunId, usage: &Usage) {
    let Some(billing) = state.billing.as_ref() else {
        return;
    };
    if usage.estimated {
        tracing::warn!(%run_id, "用量来自估算，不参与计费（release 已跳过）");
        return;
    }
    let Some(pool) = state.db.as_ref() else {
        tracing::warn!(%run_id, "没有数据库，release 失败后无法落 settle_pending");
        return;
    };

    let request = RunReleaseRequest {
        idempotency_key: run_release_key(run_id),
        user_id: user_id.to_owned(),
        run_id: run_id.to_string(),
        usage: serde_json::to_value(usage).unwrap_or(Value::Null),
    };

    match billing.release_run(&request).await {
        Ok(receipt) => {
            state.telemetry.billing_settlement("ok");
            tracing::info!(
                %run_id,
                charged_credits = receipt.charged_credits.unwrap_or_default(),
                "回合用量已 release"
            );
        }
        Err(error) => {
            let payload = serde_json::to_value(&request).unwrap_or(Value::Null);
            persist_failure(state, pool, run_id.as_uuid(), payload, &error).await;
        }
    }
}

/// 子 agent / task 的独立 charge（issue #231 P2）。
///
/// 子 run 有自己的 `run_id`，与父 release 的幂等键不同；父 run 的用量在
/// 配置了账单时**不再归集**子代理调用（见 `conversation` 的收口逻辑），
/// 所以这里不会重复计费。
pub async fn charge_subagent_usage(
    state: &AppState,
    user_id: &str,
    run_id: RunId,
    parent_run_id: Option<RunId>,
    usage: &Usage,
) {
    let Some(billing) = state.billing.as_ref() else {
        return;
    };
    if usage.estimated {
        tracing::warn!(%run_id, "子代理用量来自估算，不参与计费（charge 已跳过）");
        return;
    }
    let Some(pool) = state.db.as_ref() else {
        tracing::warn!(%run_id, "没有数据库，子代理 charge 失败后无法落 settle_pending");
        return;
    };

    let request = ChargeRequest {
        idempotency_key: subagent_charge_key(run_id),
        user_id: user_id.to_owned(),
        run_id: run_id.to_string(),
        parent_run_id: parent_run_id.map(|parent| parent.to_string()),
        usage: serde_json::to_value(usage).unwrap_or(Value::Null),
    };

    match billing.charge_usage(&request).await {
        Ok(receipt) => {
            state.telemetry.billing_settlement("ok");
            tracing::info!(
                %run_id,
                charged_credits = receipt.charged_credits.unwrap_or_default(),
                "子代理用量已 charge"
            );
        }
        Err(error) => {
            // worker 用 `kind` 区分 charge / release；没有 `kind` 的历史行按 release 处理。
            let payload = json!({"kind": "charge", "request": request});
            persist_failure(state, pool, run_id.as_uuid(), payload, &error).await;
        }
    }
}

/// 按 [`RetryClass`] 落 `run_settlements`：可重试保持 pending，其余 settled + error。
async fn persist_failure(
    state: &AppState,
    pool: &sqlx::PgPool,
    run_id: uuid::Uuid,
    payload: Value,
    error: &roostbot_billing::ConsoleError,
) {
    let class = classify_error(error);
    let (status, last_error) = match class {
        RetryClass::Retryable => (SettlementStatus::Pending, Some(error.to_string())),
        RetryClass::AlreadySettled => (SettlementStatus::Settled, None),
        RetryClass::Permanent => (SettlementStatus::Settled, Some(error.to_string())),
    };
    let outcome = match class {
        RetryClass::Retryable => "retry",
        RetryClass::AlreadySettled => "already_settled",
        RetryClass::Permanent => "rejected",
    };
    state.telemetry.billing_settlement(outcome);

    let settlement = NewRunSettlement {
        run_id,
        payload,
        status,
        attempts: 1,
        charged_credits: None,
        next_at: Utc::now() + INITIAL_SETTLEMENT_BACKOFF,
        last_error,
    };
    match RunSettlementRepo::insert(pool, &settlement).await {
        Ok(_) => tracing::warn!(
            %run_id,
            class = class.as_str(),
            error = %error,
            "release / charge 失败，已按分类落库（pending 由 worker 重试）"
        ),
        Err(db_error) => tracing::error!(
            %run_id,
            class = class.as_str(),
            error = %error,
            db_error = %db_error,
            "release / charge 失败且 settle_pending 落库失败：这条账单只留在日志里"
        ),
    }
}

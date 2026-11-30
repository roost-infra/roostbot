//! #231：回合结束时的 Console release / subagent charge 与 settle_pending 落库。
//!
//! **先落意图，再调 Console**（#231 review）：可计费的回合收尾不能依赖“Console
//! 失败后还能不能补写数据库”。这里先把请求原样写进 `run_settlements`（pending），
//! 再发 Console；成功后再把同一行标成 settled 并记 `charged_credits`。这样：
//!
//! - Console 不可达 / 进程在调用前退出 → 意图已是 pending，worker 会用同一幂等键重试；
//! - Console 成功但回写状态失败 → 行仍是 pending，worker 重试时 Console 按幂等键去重；
//! - 409 已结算 → 行以 settled 留痕（`charged_credits` 为空，worker 成功回执可补写）。
//!
//! 分类与落库方式见 [`roostbot_billing::RetryClass`]。
//!
//! 本模块只在 `AppState::billing` 有值（部署配置了 Console）时生效：
//! 未配置账单的部署不应因为一次网络调用而改变回合收尾语义。

use std::future::Future;

use chrono::{TimeDelta, Utc};
use roostbot_billing::{
    ChargeRequest, ConsoleError, RetryClass, RunReleaseRequest, UsageReceipt, classify_error,
    run_release_key, subagent_charge_key,
};
use roostbot_core::{RunId, Usage};
use roostbot_db::{NewRunSettlement, RunSettlementRepo, SettlementStatus};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::state::AppState;

/// 第一次把失败请求放进队列后多久重试。worker 之后的退避从 5s 指数增长。
const INITIAL_SETTLEMENT_BACKOFF: TimeDelta = TimeDelta::seconds(30);

/// 回合终态后结算模型用量。
///
/// - 先写 pending 意图；Console 成功后标 settled（记 `charged_credits`）；
/// - 409：Console 已结算，标 settled（不重复扣）；
/// - 其余失败：按 [`RetryClass`] 更新同一行（可重试保持 pending，其余 settled + error）。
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
        tracing::warn!(%run_id, "没有数据库，结算意图无法先落库（release 只在 Console 成功后留日志）");
        return;
    };

    let request = RunReleaseRequest {
        idempotency_key: run_release_key(run_id),
        user_id: user_id.to_owned(),
        run_id: run_id.to_string(),
        usage: serde_json::to_value(usage).unwrap_or(Value::Null),
    };
    let payload = serde_json::to_value(&request).unwrap_or(Value::Null);
    settle_durably(state, pool, run_id.as_uuid(), payload, || {
        billing.release_run(&request)
    })
    .await;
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
        tracing::warn!(%run_id, "没有数据库，结算意图无法先落库（charge 只在 Console 成功后留日志）");
        return;
    };

    let request = ChargeRequest {
        idempotency_key: subagent_charge_key(run_id),
        user_id: user_id.to_owned(),
        run_id: run_id.to_string(),
        parent_run_id: parent_run_id.map(|parent| parent.to_string()),
        usage: serde_json::to_value(usage).unwrap_or(Value::Null),
    };
    // worker 用 `kind` 区分 charge / release；没有 `kind` 的历史行按 release 处理。
    let payload = json!({"kind": "charge", "request": request});
    settle_durably(state, pool, run_id.as_uuid(), payload, || {
        billing.charge_usage(&request)
    })
    .await;
}

/// 先持久化意图，再调用 Console，最后按回执推进同一行。
///
/// `call` 只负责发请求（release 或 charge）；落库与分类都在这里。
async fn settle_durably<F, Fut>(
    state: &AppState,
    pool: &PgPool,
    run_id: uuid::Uuid,
    payload: Value,
    call: F,
) where
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = Result<UsageReceipt, ConsoleError>> + Send,
{
    let intent = NewRunSettlement {
        run_id,
        payload: payload.clone(),
        status: SettlementStatus::Pending,
        attempts: 0,
        charged_credits: None,
        next_at: Utc::now() + INITIAL_SETTLEMENT_BACKOFF,
        last_error: None,
    };
    match RunSettlementRepo::insert(pool, &intent).await {
        Ok(true) => tracing::debug!(%run_id, "结算意图已落库，开始调用 Console"),
        Ok(false) => tracing::debug!(%run_id, "同一 run 已有结算行，沿用旧行（幂等）"),
        Err(db_error) => tracing::error!(
            %run_id,
            db_error = %db_error,
            "结算意图落库失败：远端失败时这条账单只剩日志（仍会先尝试 Console）"
        ),
    }

    match call().await {
        Ok(receipt) => {
            state.telemetry.billing_settlement("ok");
            tracing::info!(
                %run_id,
                charged_credits = receipt.charged_credits.unwrap_or_default(),
                "回合用量已结算"
            );
            match RunSettlementRepo::mark_settled(pool, run_id, receipt.charged_credits).await {
                Ok(true) => {}
                Ok(false) => {
                    // 首次意图落库失败（或行已被别的认领者推进）时，`mark_settled`
                    // 会更新 0 行；这里补写一条 settled 回执，保证 Console 已结算的
                    // 请求仍有本地记录。行已存在时 `insert` 冲突忽略（不覆盖）。
                    let settled = NewRunSettlement {
                        run_id,
                        payload,
                        status: SettlementStatus::Settled,
                        attempts: 1,
                        charged_credits: receipt.charged_credits,
                        next_at: Utc::now(),
                        last_error: None,
                    };
                    match RunSettlementRepo::insert(pool, &settled).await {
                        Ok(true) => tracing::warn!(
                            %run_id,
                            charged_credits = receipt.charged_credits.unwrap_or_default(),
                            "本地无待结算行，已补写 Console 成功回执"
                        ),
                        Ok(false) => tracing::warn!(
                            %run_id,
                            charged_credits = receipt.charged_credits.unwrap_or_default(),
                            "Console 已结算，但本地行已存在且不可回写（金额可能未落库）"
                        ),
                        Err(db_error) => tracing::error!(
                            %run_id,
                            db_error = %db_error,
                            "Console 已结算且本地无待结算行，补写回执失败"
                        ),
                    }
                }
                Err(db_error) => tracing::error!(
                    %run_id,
                    db_error = %db_error,
                    "Console 已结算但回写 run_settlements 失败（行仍 pending，worker 会重试；幂等键防重复扣）"
                ),
            }
        }
        Err(error) => record_failure(state, pool, run_id, payload, &error).await,
    }
}

/// 按 [`RetryClass`] 落 `run_settlements`：优先更新已存在的意图行，没有就插入。
///
/// 更新优先是为了不覆盖并发认领者已经推进的状态；插入兜底是为了覆盖“意图一开始
/// 就没落库”的部署（旧行 / 数据库瞬时故障）。
async fn record_failure(
    state: &AppState,
    pool: &PgPool,
    run_id: uuid::Uuid,
    payload: Value,
    error: &ConsoleError,
) {
    let class = classify_error(error);
    let outcome = match class {
        RetryClass::Retryable => "retry",
        RetryClass::AlreadySettled => "already_settled",
        RetryClass::Permanent => "rejected",
    };
    state.telemetry.billing_settlement(outcome);

    let next_at = Utc::now() + INITIAL_SETTLEMENT_BACKOFF;
    let error_text = error.to_string();
    let updated = match class {
        RetryClass::Retryable => {
            RunSettlementRepo::mark_retryable(pool, run_id, &error_text, next_at).await
        }
        RetryClass::AlreadySettled => RunSettlementRepo::mark_settled(pool, run_id, None).await,
        RetryClass::Permanent => RunSettlementRepo::mark_rejected(pool, run_id, &error_text).await,
    };
    match updated {
        Ok(true) => {
            tracing::warn!(
                %run_id,
                class = class.as_str(),
                error = %error,
                "release / charge 失败，已更新待结算行（pending 由 worker 重试）"
            );
            return;
        }
        Ok(false) => {}
        Err(db_error) => tracing::error!(
            %run_id,
            class = class.as_str(),
            db_error = %db_error,
            "release / charge 失败，更新待结算行失败，尝试插入"
        ),
    }

    let (status, last_error) = match class {
        RetryClass::Retryable => (SettlementStatus::Pending, Some(error_text)),
        RetryClass::AlreadySettled => (SettlementStatus::Settled, None),
        RetryClass::Permanent => (SettlementStatus::Settled, Some(error_text)),
    };
    let settlement = NewRunSettlement {
        run_id,
        payload,
        status,
        attempts: 1,
        charged_credits: None,
        next_at,
        last_error,
    };
    match RunSettlementRepo::insert(pool, &settlement).await {
        Ok(true) => tracing::warn!(
            %run_id,
            class = class.as_str(),
            error = %error,
            "release / charge 失败，已按分类落库（pending 由 worker 重试）"
        ),
        Ok(false) => tracing::warn!(
            %run_id,
            class = class.as_str(),
            error = %error,
            "release / charge 失败，但同一 run 已有结算行（不覆盖既有状态）"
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

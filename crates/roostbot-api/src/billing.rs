//! #231：回合结束时的 Console release 与 settle_pending 落库。
//!
//! Console 不可达时**不丢账单**：把 release 请求原样写进 `run_settlements`，
//! worker 用同一个幂等键重试。分类与落库方式见 [`roostbot_billing::RetryClass`]。
//!
//! 本模块只在 `AppState::billing` 有值（部署配置了 Console）时生效：
//! 未配置账单的部署不应因为一次网络调用而改变回合收尾语义。

use chrono::{TimeDelta, Utc};
use roostbot_billing::{ReleaseRequest, RetryClass, run_release_key};
use roostbot_core::{RunId, Usage};
use roostbot_db::{NewRunSettlement, RunSettlementRepo, SettlementStatus};
use serde_json::Value;

use crate::state::AppState;

/// 第一次把 release 放进队列后多久重试。worker 之后的退避从 5s 指数增长。
const INITIAL_SETTLEMENT_BACKOFF: TimeDelta = TimeDelta::seconds(30);

/// 回合终态后结算模型用量。
///
/// - 成功：只记日志 / 指标（Console 是账本，本地不存成功副本）；
/// - 可重试失败（网络 / 5xx / 401/402/403/404）：落 `run_settlements` pending；
/// - 409：Console 已结算，按 settled 留一行（不再重试、不重复扣）；
/// - 其余 4xx：settled + error（重试没有意义，但仍留痕）。
///
/// `usage.estimated` 明确不能用于计费（`roostbot-core::Usage` 的约定），
/// 这种情况直接跳过而不是把估算值推给 Console。
pub async fn release_run_usage(state: &AppState, user_id: &str, run_id: RunId, usage: &Usage) {
    let Some(billing) = state.billing.as_ref() else {
        return;
    };
    if usage.estimated {
        tracing::warn!(
            %run_id,
            "用量来自估算，不参与计费（release 已跳过）"
        );
        return;
    }
    let Some(pool) = state.db.as_ref() else {
        tracing::warn!(%run_id, "没有数据库，release 失败后无法落 settle_pending");
        return;
    };

    let payload = serde_json::to_value(usage).unwrap_or(Value::Null);
    let request = ReleaseRequest {
        idempotency_key: run_release_key(run_id),
        user_id: user_id.to_owned(),
        run_id: run_id.to_string(),
        usage: payload,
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
            let class = error.class();
            let status = match class {
                RetryClass::Retryable => SettlementStatus::Pending,
                RetryClass::AlreadySettled | RetryClass::Permanent => SettlementStatus::Settled,
            };
            let next_at = Utc::now() + INITIAL_SETTLEMENT_BACKOFF;
            let payload = serde_json::to_value(&request).unwrap_or(Value::Null);
            let last_error = match class {
                RetryClass::AlreadySettled => None,
                RetryClass::Retryable | RetryClass::Permanent => Some(error.to_string()),
            };
            let outcome = match class {
                RetryClass::Retryable => "retry",
                RetryClass::AlreadySettled => "already_settled",
                RetryClass::Permanent => "rejected",
            };
            state.telemetry.billing_settlement(outcome);

            let settlement = NewRunSettlement {
                run_id: run_id.as_uuid(),
                payload,
                status,
                attempts: 1,
                charged_credits: None,
                next_at,
                last_error,
            };
            match RunSettlementRepo::insert(pool, &settlement).await {
                Ok(_) => tracing::warn!(
                    %run_id,
                    class = class.as_str(),
                    error = %error,
                    "release 失败，已按分类落库（pending 由 worker 重试）"
                ),
                Err(db_error) => tracing::error!(
                    %run_id,
                    class = class.as_str(),
                    error = %error,
                    db_error = %db_error,
                    "release 失败且 settle_pending 落库失败：这条账单只留在日志里"
                ),
            }
        }
    }
}

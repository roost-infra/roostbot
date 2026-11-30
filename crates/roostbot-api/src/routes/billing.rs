//! 用户套餐 / 用量：`GET /api/v1/billing/roost`（issue #234）。
//!
//! 数据源是 Console 的 `POST /api/auth/validate`，**不是**同名代理：
//! Console 没有 `/api/v1/billing/roost`，钱包与套餐的真相在 validate。
//!
//! - `ROOSTBOT_CONSOLE_BASE_URL` 未配置 → `200 {enabled:false, available:false}`，
//!   不回空账单、不回 0（"没配置"与"余额为零"是两件事）；
//! - 配了基地址但没配服务密钥 → `enabled:true, available:false`（部署不完整）；
//! - Console 不可达 / 响应无法解析 → `200 {enabled:true, available:false}`，
//!   **不伪造余额**；
//! - Console 明确回 4xx/5xx（含 429）→ 状态码、`Retry-After` 与响应体原样透传，
//!   前端据此退避；这不是本服务的故障。
//!
//! 凭据：服务 HMAC + `X-User-Id`（[`roostbot_billing::ConsoleClient`]），
//! 不转发调用方的用户 Bearer。当前按 user 查询；org 级套餐/成员权限见 #232。
//!
//! 字段映射（与 `apps/web/src/lib/roostBilling.ts` 对齐）：
//! `plan_display_name`（或 `plan`）→ `plan`，`access_tier` → `access_tier`，
//! `quota.*` → `remaining_credits` / `credit_limit` / `used_credits` / `allowed`。
//! 月度用量与发票仍在 Console，本服务不重建。

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;
use serde_json::Number;

use crate::auth::Principal;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use roostbot_billing::{BillingClientError, ConsoleClient, ValidateResponse, decode_secret};

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/billing/roost", || {
    get(roost_billing)
})];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 前端 `PlanPanel` 读的形状。缺数据时字段是 `null`，不是 `0`。
#[derive(Debug, Serialize)]
struct RoostBilling {
    enabled: bool,
    available: bool,
    plan: Option<String>,
    access_tier: Option<i64>,
    remaining_credits: Option<Number>,
    credit_limit: Option<Number>,
    used_credits: Option<Number>,
    allowed: Option<bool>,
}

impl RoostBilling {
    fn disabled() -> Self {
        Self {
            enabled: false,
            available: false,
            plan: None,
            access_tier: None,
            remaining_credits: None,
            credit_limit: None,
            used_credits: None,
            allowed: None,
        }
    }

    fn unavailable() -> Self {
        Self {
            enabled: true,
            available: false,
            ..Self::disabled()
        }
    }

    fn from_validate(validate: ValidateResponse) -> Self {
        let plan = validate.plan_name().map(str::to_owned);
        let quota = validate.quota.unwrap_or_default();
        Self {
            enabled: true,
            available: true,
            plan,
            access_tier: validate.access_tier,
            remaining_credits: quota.remaining_credits,
            credit_limit: quota.credit_limit,
            used_credits: quota.used_credits,
            allowed: quota.allowed,
        }
    }
}

/// `GET /api/v1/billing/roost`
pub async fn roost_billing(State(state): State<AppState>, principal: Principal) -> Response {
    let Some(base) = state.integrations.console_base_url.as_deref() else {
        return Json(RoostBilling::disabled()).into_response();
    };
    let Some(service) = state.integrations.console_service.as_ref() else {
        tracing::warn!(
            "Console 基地址已配置但缺少 ROOSTBOT_CONSOLE_SERVICE_SECRET；计费按 available:false 返回"
        );
        return Json(RoostBilling::unavailable()).into_response();
    };
    let Some(secret) = decode_secret(service.secret_base64()) else {
        tracing::warn!("Console 服务密钥不是合法 base64；计费按 available:false 返回");
        return Json(RoostBilling::unavailable()).into_response();
    };

    let client = ConsoleClient::new(base, service.name(), secret);
    match client.validate_user(&principal.user_id).await {
        Ok(validate) => Json(RoostBilling::from_validate(validate)).into_response(),
        Err(BillingClientError::Status {
            status,
            content_type,
            retry_after,
            body,
        }) => {
            // 上游的回答（401/429/5xx）原样返回：前端按 Retry-After 退避。
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = status;
            if let Some(content_type) = content_type {
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, content_type);
            }
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, retry_after);
            }
            response
        }
        Err(BillingClientError::Unconfigured) => Json(RoostBilling::disabled()).into_response(),
        Err(err) => {
            tracing::warn!(error = %err, "Console validate 不可用；返回 available:false");
            Json(RoostBilling::unavailable()).into_response()
        }
    }
}

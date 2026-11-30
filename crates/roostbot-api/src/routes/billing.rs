//! 计费查询（批次 12b，1 条）：`GET /api/v1/billing/roost`。
//!
//! **只查 Console**：不建计费表、订单表，不处理支付回调，不缓存、不算账
//! （Console 是钱包/订单/套餐权益的唯一真相）。
//! - `ROOSTBOT_CONSOLE_BASE_URL` 未配置 → **503 `console_unconfigured`**
//!   （不回空账单、不回 0：那是两件不同的事）；
//! - 配了 → `GET {base}/api/auth/validate`（#234 的 Console validate；**不再**
//!   转发同名的 `/api/v1/billing/roost`），把上游的**状态码与响应体原样**返回
//!   （含上游 4xx/5xx——那是上游对这次查询的回答，不是本服务的故障）；
//! - 上游不可达 / 超时 → 502 `console_unavailable`。
//!
//! 透传的头只有 `Content-Type` 与 `Retry-After`（429 时前端据此退避）；
//! `Set-Cookie` 之类的头不跟着上：console 与本服务不同源，转发它没有语义。
//!
//! 凭据：把调用方的 `Authorization` 原样带给 Console（与行情代理对私有接口的
//! 做法一致）。Console 地址由运维配置，属于同一信任域；本服务不存储任何计费凭据。
//! 用户 → 组织的 resolve 在 Console 侧完成（#232），本服务只透传 401/403。
//!
//! 支付下单/轮询走部署层（nginx）的 `/console-api/` 同源代理，直接到 Console；
//! 本服务没有对应路由，也不接收支付回调。

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, header};
use axum::response::Response;
use axum::routing::get;

use crate::auth::Principal;
use crate::error::billing::BillingError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use roostbot_billing::{BillingClientError, ConsoleBillingClient};

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/billing/roost", || {
    get(roost_billing)
})];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/billing/roost`
pub async fn roost_billing(
    State(state): State<AppState>,
    _principal: Principal,
    headers: HeaderMap,
) -> Result<Response, BillingError> {
    let Some(base) = state.integrations.console_base_url.as_deref() else {
        return Err(BillingError::Unconfigured);
    };
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let upstream = ConsoleBillingClient::new(base)
        .fetch_validate(authorization)
        .await
        .map_err(|err| match err {
            BillingClientError::Unconfigured => BillingError::Unconfigured,
            BillingClientError::Unavailable(message) => BillingError::Unavailable(message),
        })?;

    // 原样返回：状态码与响应体逐字节透传，不重新序列化（避免改掉上游的字段精度）。
    let mut response = Response::new(Body::from(upstream.body));
    *response.status_mut() = upstream.status;
    if let Some(content_type) = upstream.content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    if let Some(retry_after) = upstream.retry_after {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, retry_after);
    }
    Ok(response)
}

//! 计费转发（批次 12b，1 条）：`GET /api/v1/billing/roost`。
//!
//! **只转发**：不建计费表、不缓存、不算账（规格 §4「billing 只转发」）。
//! - `ROOSTBOT_CONSOLE_BASE_URL` 未配置 → **503 `console_unconfigured`**
//!   （不回空账单、不回 0：那是两件不同的事）；
//! - 配了 → `GET {base}/api/v1/billing/roost`，把上游的**状态码与响应体原样**
//!   返回（含上游 4xx/5xx——那是上游对这次查询的回答，不是本服务的故障）；
//! - 上游不可达 / 超时 → 502 `console_unavailable`。
//!
//! 透传的头只有 `Content-Type` 与 `Retry-After`（429 时前端据此退避）；
//! `Set-Cookie` 之类的头不跟着上：console 与本服务不同源，转发它没有语义。
//!
//! 凭据：把调用方的 `Authorization` 原样带给 console（与行情代理对私有接口的
//! 做法一致）。console 地址由运维配置，属于同一信任域；本服务不存储任何计费凭据。

use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, header};
use axum::response::Response;
use axum::routing::get;

use crate::auth::Principal;
use crate::error::billing::BillingError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/billing/roost", || {
    get(roost_billing)
})];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 转发路径：上游需要提供与本服务**同名**的路径（与行情代理的约定一致）。
pub const UPSTREAM_PATH: &str = "/api/v1/billing/roost";

/// 上游超时。计费查询是交互式读，宁可快速失败让前端重试。
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// 共享 HTTP 客户端：连接池只建一次。
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(UPSTREAM_TIMEOUT)
            .user_agent("roostbot-billing-proxy")
            .build()
            .expect("构造 HTTP 客户端失败")
    })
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
    let url = format!("{base}{UPSTREAM_PATH}");

    let mut request = http_client()
        .get(url)
        .header(header::ACCEPT, "application/json");
    if let Some(authorization) = headers.get(header::AUTHORIZATION) {
        request = request.header(header::AUTHORIZATION, authorization.clone());
    }
    let upstream = request
        .send()
        .await
        .map_err(|err| BillingError::Unavailable(err.to_string()))?;

    let status = upstream.status();
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let retry_after = upstream.headers().get(header::RETRY_AFTER).cloned();
    let body = upstream
        .bytes()
        .await
        .map_err(|err| BillingError::Unavailable(err.to_string()))?;

    // 原样返回：状态码与响应体逐字节透传，不重新序列化（避免改掉上游的字段精度）。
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
    Ok(response)
}

//! 微信渠道绑定：`/api/v1/wechat/*`（批次 12a，5 条）。
//!
//! 握手 / 状态机在 [`crate::integrations::wechat`]；这里只做取参与响应。
//! `GET /status` 是唯一在未配置时仍回 200 的路由：它回 `configured: false`，
//! 其余路由一律 503 `integration_unconfigured`。

use axum::Json;
use axum::extract::{Query, State};
use axum::http::Method;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::Value;

use crate::auth::Principal;
use crate::error::integration::IntegrationError;
use crate::integrations::wechat as service;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/wechat/status", || get(status)),
    route(Method::GET, "/api/v1/wechat/qrcode", || get(qrcode)),
    route(Method::GET, "/api/v1/wechat/qr-status", || get(qr_status)),
    route(Method::GET, "/api/v1/wechat/recent", || get(recent)),
    route(Method::POST, "/api/v1/wechat/unbind", || post(unbind)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/wechat/status` —— 未配置也回 200，如实 `configured: false`。
pub async fn status(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(service::status(&state, &principal.user_id).await?))
}

/// `GET /api/v1/wechat/qrcode`。
pub async fn qrcode(
    State(state): State<AppState>,
    _principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(service::qrcode(&state).await?))
}

#[derive(Debug, Deserialize)]
pub struct QrStatusQuery {
    /// 契约名；旧前端用 `qr_value`，两者都接受。
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub qr_value: Option<String>,
    /// `scaned_but_redirect` 时前端回传的重定向主机。
    #[serde(default)]
    pub base_url: Option<String>,
}

/// `GET /api/v1/wechat/qr-status?ticket=…`。
pub async fn qr_status(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<QrStatusQuery>,
) -> Result<Json<Value>, IntegrationError> {
    let ticket = query
        .ticket
        .as_deref()
        .or(query.qr_value.as_deref())
        .unwrap_or_default();
    Ok(Json(
        service::qr_status(
            &state,
            &principal.user_id,
            ticket,
            query.base_url.as_deref(),
        )
        .await?,
    ))
}

#[derive(Debug, Deserialize)]
pub struct RecentQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /api/v1/wechat/recent?limit=10`。
pub async fn recent(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<RecentQuery>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::recent(&state, &principal.user_id, query.limit.unwrap_or(20)).await?,
    ))
}

/// `POST /api/v1/wechat/unbind`。
pub async fn unbind(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(service::unbind(&state, &principal.user_id).await?))
}

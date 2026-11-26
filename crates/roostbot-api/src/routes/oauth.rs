//! 订阅账号登录：`/api/v1/oauth/*`（批次 12a，6 条）。
//!
//! 状态机（device flow / Claude PKCE）在 [`crate::integrations::oauth`]；
//! 这里只做路径参数与请求体的解包。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::Method;
use axum::routing::{delete, get, post};
use serde_json::Value;

use crate::auth::Principal;
use crate::error::integration::IntegrationError;
use crate::integrations::oauth as service;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/oauth/{key}/status", || get(status)),
    route(Method::DELETE, "/api/v1/oauth/{key}", || delete(disconnect)),
    route(Method::POST, "/api/v1/oauth/{key}/device/initiate", || {
        post(device_initiate)
    }),
    route(Method::POST, "/api/v1/oauth/{key}/device/poll", || {
        post(device_poll)
    }),
    route(Method::POST, "/api/v1/oauth/claude/initiate", || {
        post(claude_initiate)
    }),
    route(Method::POST, "/api/v1/oauth/claude/callback", || {
        post(claude_callback)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/oauth/{key}/status`。
pub async fn status(
    State(state): State<AppState>,
    principal: Principal,
    Path(key): Path<String>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::status(&state, &principal.user_id, &key).await?,
    ))
}

/// `DELETE /api/v1/oauth/{key}`。
pub async fn disconnect(
    State(state): State<AppState>,
    principal: Principal,
    Path(key): Path<String>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::disconnect(&state, &principal.user_id, &key).await?,
    ))
}

/// `POST /api/v1/oauth/{key}/device/initiate`。
pub async fn device_initiate(
    State(state): State<AppState>,
    principal: Principal,
    Path(key): Path<String>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::device_initiate(&state, &principal.user_id, &key).await?,
    ))
}

/// `POST /api/v1/oauth/{key}/device/poll`。
pub async fn device_poll(
    State(state): State<AppState>,
    principal: Principal,
    Path(key): Path<String>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::device_poll(&state, &principal.user_id, &key).await?,
    ))
}

/// `POST /api/v1/oauth/claude/initiate`。
pub async fn claude_initiate(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::claude_initiate(&state, &principal.user_id).await?,
    ))
}

/// `POST /api/v1/oauth/claude/callback`。
pub async fn claude_callback(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<service::CallbackBody>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::claude_callback(&state, &principal.user_id, &body).await?,
    ))
}

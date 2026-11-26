//! 连接应用：`/api/v1/connected-apps/*`（批次 12a，5 条）。
//!
//! 上游目录 / 本地账号 / project key 的状态在
//! [`crate::integrations::connected_apps`]；这里只解包请求体。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::Method;
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use serde_json::Value;

use crate::auth::Principal;
use crate::error::integration::IntegrationError;
use crate::integrations::connected_apps as service;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/connected-apps", || get(list)),
    route(
        Method::POST,
        "/api/v1/connected-apps/{slug}/connect",
        || post(connect),
    ),
    route(
        Method::DELETE,
        "/api/v1/connected-apps/accounts/{account_id}",
        || delete(disconnect),
    ),
    route(Method::PUT, "/api/v1/connected-apps/key", || put(save_key)),
    route(Method::DELETE, "/api/v1/connected-apps/key", || {
        delete(clear_key)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/connected-apps`。
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(service::list(&state, &principal.user_id).await?))
}

#[derive(Debug, Deserialize, Default)]
pub struct ConnectBody {
    #[serde(default)]
    pub alias: Option<String>,
}

/// `POST /api/v1/connected-apps/{slug}/connect`。
pub async fn connect(
    State(state): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
    body: Option<Json<ConnectBody>>,
) -> Result<Json<Value>, IntegrationError> {
    let alias = body
        .and_then(|Json(body)| body.alias)
        .filter(|alias| !alias.trim().is_empty());
    Ok(Json(
        service::connect(&state, &principal.user_id, &slug, alias.as_deref()).await?,
    ))
}

/// `DELETE /api/v1/connected-apps/accounts/{account_id}`。
pub async fn disconnect(
    State(state): State<AppState>,
    principal: Principal,
    Path(account_id): Path<String>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::disconnect(&state, &principal.user_id, &account_id).await?,
    ))
}

/// `PUT /api/v1/connected-apps/key`。
pub async fn save_key(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<service::PutKeyBody>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::save_key(&state, &principal.user_id, &body).await?,
    ))
}

/// `DELETE /api/v1/connected-apps/key`。
pub async fn clear_key(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(service::clear_key(&state, &principal.user_id).await?))
}

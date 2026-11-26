//! 财报日历：`GET /api/v1/calendar/earnings`（批次 12a，1 条）。
//!
//! 未配置 `ROOSTBOT_CALENDAR_BASE_URL` → 503 `integration_unconfigured`；
//! 已配置 → 代理上游并按 `from/to` 缓存 5 分钟（见
//! [`crate::integrations::calendar`]）。

use axum::Json;
use axum::extract::{Query, State};
use axum::http::Method;
use axum::routing::get;
use serde::Deserialize;
use serde_json::Value;

use crate::auth::Principal;
use crate::error::integration::IntegrationError;
use crate::integrations::calendar as service;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/calendar/earnings", || {
    get(earnings)
})];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Deserialize)]
pub struct EarningsQuery {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
}

/// `GET /api/v1/calendar/earnings?from=YYYY-MM-DD&to=YYYY-MM-DD`。
pub async fn earnings(
    State(state): State<AppState>,
    _principal: Principal,
    Query(query): Query<EarningsQuery>,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(
        service::earnings(&state, query.from.as_deref(), query.to.as_deref()).await?,
    ))
}

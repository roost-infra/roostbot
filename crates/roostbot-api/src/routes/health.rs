//! 健康检查。`/health` 是 docker healthcheck 用的，必须永远轻量；`ready` 会探数据库。
//!
//! 注意：没配 `DATABASE_URL` 时 `AppState` 用内存 store 兜底，这是自托管/开发的
//! **正常状态**，`ready` 必须报 200 而不是降级。

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;

use crate::state::AppState;
use axum::http::Method;
use axum::routing::get;

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/health", || get(health)),
    route(Method::GET, "/health/live", || get(live)),
    route(Method::GET, "/health/ready", || get(ready)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

pub async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok", "service": "roostbot", "version": env!("CARGO_PKG_VERSION") }))
}

pub async fn live() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

/// 就绪：
/// - 没配库（内存模式）→ 200 + `{"status":"ready","store":"memory"}`，这是正常状态；
/// - 配了库 → `select 1` 探活，成功 200 + `store: "postgres"`，失败 503。
pub async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::OK,
            Json(json!({ "status": "ready", "store": "memory" })),
        );
    };

    match sqlx::query_scalar::<_, i32>("select 1").fetch_one(db).await {
        Ok(_) => (
            StatusCode::OK,
            Json(json!({ "status": "ready", "store": "postgres" })),
        ),
        Err(err) => {
            tracing::warn!(error = %err, "就绪探针失败");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "degraded", "detail": "database unreachable" })),
            )
        }
    }
}

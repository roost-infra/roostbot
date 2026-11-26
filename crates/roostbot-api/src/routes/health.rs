//! 健康检查。`/health` 是 docker healthcheck 用的，必须永远轻量；`ready` 会探数据库。

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;

use crate::state::AppState;

pub async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok", "service": "roostbot", "version": env!("CARGO_PKG_VERSION") }))
}

pub async fn live() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

/// 就绪：数据库可达才算 ready；不可达返回 503（与 Python 版语义一致）。
pub async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "degraded", "detail": "database unconfigured" })),
        );
    };

    match sqlx::query_scalar::<_, i32>("select 1").fetch_one(db).await {
        Ok(_) => (StatusCode::OK, Json(json!({ "status": "ready" }))),
        Err(err) => {
            tracing::warn!(error = %err, "就绪探针失败");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "degraded", "detail": "database unreachable" })),
            )
        }
    }
}

//! 路由装配：从 `contract::ROUTES` 构建，不在这里重复写路径。
//!
//! 层顺序（由外到内）：Timeout → RequestId → Trace → CORS → 路由。
//! 注意 **不做 gzip 包装**：SSE 压缩会破坏增量输出，Python 版也是选择性压缩。

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::MethodRouter;
use tower_http::cors::{Any, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::contract::ROUTES;
use crate::state::AppState;

pub fn router(state: AppState) -> Router {
    // 同一路径的多个方法合并成一个 MethodRouter（route 不能被调用两次）。
    let mut by_path: BTreeMap<&'static str, MethodRouter<AppState>> = BTreeMap::new();
    for route in ROUTES {
        let handler = (route.make)();
        by_path
            .entry(route.path)
            .and_modify(|existing| {
                *existing = std::mem::replace(existing, MethodRouter::new()).merge(handler.clone());
            })
            .or_insert(handler);
    }

    let mut app = Router::new();
    for (path, method_router) in by_path {
        app = app.route(path, method_router);
    }

    app.layer(
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any),
    )
    .layer(PropagateRequestIdLayer::x_request_id())
    .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
    .layer(TraceLayer::new_for_http())
    .layer(TimeoutLayer::with_status_code(
        StatusCode::GATEWAY_TIMEOUT,
        Duration::from_secs(3600),
    ))
    .with_state(state)
}

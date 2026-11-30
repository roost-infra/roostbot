//! 路由装配：从各模块的 `routes::<module>::ROUTES`（经 [`crate::routes::modules`]）构建，
//! 不在这里重复写路径。
//!
//! 层顺序（由外到内）：
//! Telemetry → CatchPanic → Timeout（仅非 SSE）→ TierRefresh（#234）→ RequestId →
//! Trace → CORS → DefaultBodyLimit → 路由。
//!
//! Telemetry 必须最外层：panic 被 CatchPanic 兜成 500 之后它还能看到最终状态码，
//! 否则 5xx 指标永远是 0（最需要它的场景正好漏掉）。
//!
//! 两条工程化例外：
//! - **SSE 不设总超时**：长回合可能流几个小时，1 小时超时会把连接掐成误导性的 504；
//! - **请求体上限按路径区分**：JSON 2 MiB，工作区文件上传 64 MiB，
//!   插件上传 12 MiB（8 MiB 的 zip/tar.gz + multipart 开销，见 [`body_limit_for`]）。
//!
//! 注意 **不做 gzip 包装**：SSE 压缩会破坏增量输出，Python 版也是选择性压缩。

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::MethodRouter;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::error::panic_response;
use crate::routes::all_routes;
use crate::state::AppState;

/// 普通 HTTP 请求的总超时（SSE 除外）。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3600);

/// 默认请求体上限：2 MiB。
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// 文件上传的请求体上限：64 MiB。
pub const UPLOAD_BODY_LIMIT: usize = 64 * 1024 * 1024;

/// 技能上传的请求体上限：4 MiB。
///
/// 技能本身 ≤ 1 MiB（`MAX_SKILLS_TOTAL_BYTES`），zip 的线上限 2 MiB
/// （`MAX_SKILL_UPLOAD_BYTES`）；multipart 的 boundary 与信封字段再占一点。
pub const SKILL_UPLOAD_BODY_LIMIT: usize = 4 * 1024 * 1024;

/// 插件上传的请求体上限：12 MiB。
///
/// 包本身 ≤ 8 MiB（`MAX_PACKAGE_BYTES`），但传输是 **multipart**：boundary、
/// 头部、`subdir` 字段都要占几 KiB，按 8 MiB 卡会把恰好 8 MiB 的合法包挡在门口。
pub const PLUGIN_UPLOAD_BODY_LIMIT: usize = 12 * 1024 * 1024;

/// 发消息的请求体上限：32 MiB。
///
/// 图片随 `additional_context` 走 **base64 data URL**（前端契约），单张 5 MiB
/// 编码后约 6.7 MiB；一条消息最多 4 张（`images::MAX_IMAGES_PER_MESSAGE`），
/// 再加文本 / 信封开销。按默认 2 MiB 会在 handler 之前直接 413，图片永远到不了。
pub const MESSAGE_BODY_LIMIT: usize = 32 * 1024 * 1024;

/// 路径是否排除在 [`TimeoutLayer`] 之外。
///
/// 规则：
/// - 去掉尾斜杠后以 `/events`、`/stream`、`/watch` 结尾的路径是 SSE 长连接；
/// - `/ws/` 下的路径是 WebSocket 升级后的长连接（帧流可以开几十分钟）。
///
/// 两种都不能有总超时：1 小时的 `TimeoutLayer` 会把长连接掐成误导性的 504，
/// 而在 WS 上连 504 都发不出去（只剩一次无声断开）。
#[must_use]
pub fn is_timeout_excluded(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    path.ends_with("/events")
        || path.ends_with("/stream")
        || path.ends_with("/watch")
        || path.starts_with("/ws/")
}

/// 路径对应的请求体上限。
///
/// 规则（去掉尾斜杠后）：
/// - 含 `/files/upload` → 64 MiB（工作区文件：单次上传 + 分片 `files/uploads/*`）；
/// - 以 `/skills` 结尾 → 4 MiB（技能 zip / 多文件 JSON）；
/// - 以 `/upload` 结尾 → 4 MiB（插件清单上传，base64 信封）；
/// - 以 `/messages` 结尾 → 32 MiB（图片走 base64 data URL）；
/// - 其余 → 2 MiB。
///
/// 分片路径是 `/files/uploads/{upload_id}/parts` 这类**不以 `/files/upload`
/// 结尾**的形状，所以判"含"而不是判"结尾"：一片 16 MiB 的 base64 约 21.3 MiB，
/// 按 2 MiB 卡会把合法分片挡在门口。
#[must_use]
pub fn body_limit_for(path: &str) -> usize {
    let path = path.trim_end_matches('/');
    if path.contains("/files/upload") {
        UPLOAD_BODY_LIMIT
    } else if path.ends_with("/skills") {
        SKILL_UPLOAD_BODY_LIMIT
    } else if path.ends_with("/upload") {
        PLUGIN_UPLOAD_BODY_LIMIT
    } else if path.ends_with("/messages") {
        MESSAGE_BODY_LIMIT
    } else {
        DEFAULT_BODY_LIMIT
    }
}

pub fn router(state: AppState) -> Router {
    let mut plain: Router<AppState> = Router::new();
    let mut sse: Router<AppState> = Router::new();

    for (path, method_router) in routes_by_path() {
        // 每个路由单独设体上限：上传放宽，其余 2 MiB。
        let method_router = method_router.layer(DefaultBodyLimit::max(body_limit_for(path)));
        if is_timeout_excluded(path) {
            sse = sse.route(path, method_router);
        } else {
            plain = plain.route(path, method_router);
        }
    }

    // 档位缓存（#234，见 `crate::tier`）：已认证请求在缓存未命中 / 过期时先用
    // 自己的 Bearer 刷新 Console `access_tier`，避免 300 秒后掉回本地档位。
    // 放在 Timeout 内层：刷新带来的额外时延仍受请求总超时约束。
    let plain = plain.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        refresh_tier,
    ));

    // 匿名公开面（`/api/v1/public/*`）：按 IP 限流 + `Cache-Control: no-store`。
    // 见 `crate::ratelimit`：只按路径前缀判定，新加公开接口不需要再记一遍。
    // 放在档位刷新外层：公开面先被限流，不因为带了个 Bearer 就先打 Console。
    let plain = plain.layer(axum::middleware::from_fn(crate::ratelimit::guard));

    // 只给非 SSE 路由加总超时；SSE 是长连接，超时会把流掐成 504。
    let plain = harden(plain.layer(TimeoutLayer::with_status_code(
        StatusCode::GATEWAY_TIMEOUT,
        REQUEST_TIMEOUT,
    )));
    let sse = harden(sse);

    // 指标层：`Router::layer` 只包已匹配的路由，所以中间件一定能拿到
    // `MatchedPath`（route 模板）；未匹配的 404 不进这里（不产生 label 基数）。
    let telemetry = state.telemetry.clone();
    plain
        .merge(sse)
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            telemetry,
            roostbot_telemetry::http::track,
        ))
}

/// 请求级档位刷新（#234，逻辑在 [`crate::tier::refresh_request`]）。
///
/// 计费路由自己会把 validate 的 `access_tier` 写进缓存，这里跳过它：一次
/// 计费请求只打一次 Console。
async fn refresh_tier(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if request.uri().path() == crate::routes::billing::PATH {
        return next.run(request).await;
    }
    crate::tier::refresh_request(&state, request, next).await
}

/// 同一路径的多个方法合并成一个 `MethodRouter`（`route` 不能被调用两次）。
fn routes_by_path() -> BTreeMap<&'static str, MethodRouter<AppState>> {
    let mut by_path: BTreeMap<&'static str, MethodRouter<AppState>> = BTreeMap::new();
    for route in all_routes() {
        let handler = (route.make)();
        by_path
            .entry(route.path)
            .and_modify(|existing| {
                *existing = std::mem::replace(existing, MethodRouter::new()).merge(handler.clone());
            })
            .or_insert(handler);
    }
    by_path
}

/// 公共层（由外到内）：CatchPanic → Trace → RequestId → CORS。
///
/// CatchPanic 必须是最外层，才能兜住路由以及其它层里的 panic。
fn harden<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(TraceLayer::new_for_http())
        .layer(CatchPanicLayer::custom(panic_response))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn only_long_lived_paths_are_timeout_excluded() {
        assert!(is_timeout_excluded("/api/v1/threads/{id}/events"));
        assert!(is_timeout_excluded("/api/v1/threads/{id}/events/"));
        assert!(!is_timeout_excluded("/api/v1/threads/{id}"));
        assert!(!is_timeout_excluded("/api/v1/threads/{id}/messages"));
        assert!(!is_timeout_excluded("/health"));
        // 真实路由表：excluded 的恰好是长连接 —— SSE（events/stream/watch）与 WS。
        for route in all_routes() {
            assert_eq!(
                is_timeout_excluded(route.path),
                route.path.ends_with("/events")
                    || route.path.ends_with("/stream")
                    || route.path.ends_with("/watch")
                    || route.path.starts_with("/ws/"),
                "超时判定与路由表不一致: {}",
                route.path
            );
        }
    }

    /// SSE 判定只有一套口径：telemetry 的耗时排除与 router 的超时排除必须一致，
    /// 否则会出现"超时排除了但时长直方图没排除"（p95 被长连接拉爆）。
    #[test]
    fn telemetry_sse_detection_matches_the_router_rule() {
        for route in all_routes() {
            // WS 也是长连接（排除了总超时），但它不是 SSE：指标层按普通请求记
            // 握手耗时，不是把整条连接的寿命画进直方图。
            if route.path.starts_with("/ws/") {
                assert!(is_timeout_excluded(route.path), "{}", route.path);
                assert!(
                    !roostbot_telemetry::http::is_sse_route(route.path),
                    "WS 不是 SSE: {}",
                    route.path
                );
                continue;
            }
            assert_eq!(
                roostbot_telemetry::http::is_sse_route(route.path),
                is_timeout_excluded(route.path),
                "SSE 判定不一致: {}",
                route.path
            );
        }
    }

    #[test]
    fn body_limit_is_2_mib_except_uploads() {
        assert_eq!(
            body_limit_for("/api/v1/files/upload"),
            64 * 1024 * 1024,
            "上传路由必须放宽到 64 MiB"
        );
        assert_eq!(body_limit_for("/api/v1/files/upload/"), 64 * 1024 * 1024);
        // 分片上传的三个子路径（init/part/complete）都要放宽：一片 16 MiB 的
        // base64 信封约 21.3 MiB，按默认 2 MiB 会 413。
        for path in [
            "/api/v1/workspaces/{workspace_id}/files/uploads",
            "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}",
            "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/parts",
            "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/complete",
        ] {
            assert_eq!(body_limit_for(path), UPLOAD_BODY_LIMIT, "{path}");
        }
        // 插件上传：base64 信封需要比 2 MiB 略宽。
        assert_eq!(
            body_limit_for("/api/v1/plugins/upload"),
            PLUGIN_UPLOAD_BODY_LIMIT
        );
        assert_eq!(
            body_limit_for("/api/v1/plugins/{name}/update/upload"),
            PLUGIN_UPLOAD_BODY_LIMIT
        );
        // 技能上传：zip ≤ 2 MiB + multipart 开销 / 多文件 JSON。
        assert_eq!(body_limit_for("/api/v1/skills"), SKILL_UPLOAD_BODY_LIMIT);
        assert_eq!(
            body_limit_for("/api/v1/workspaces/{workspace_id}/skills"),
            SKILL_UPLOAD_BODY_LIMIT
        );
        // 发消息要装下 4 张 5 MiB 图片的 base64 信封。
        assert_eq!(
            body_limit_for("/api/v1/threads/{id}/messages"),
            MESSAGE_BODY_LIMIT
        );
        assert_eq!(
            body_limit_for("/api/v1/rooms/{room_id}/messages"),
            MESSAGE_BODY_LIMIT
        );
        assert_eq!(body_limit_for("/health"), 2 * 1024 * 1024);
        // 已注册的路由：上传放宽，其余一律默认。
        for route in all_routes() {
            let expected = if route.path.contains("/files/upload") {
                UPLOAD_BODY_LIMIT
            } else if route.path.ends_with("/skills") {
                SKILL_UPLOAD_BODY_LIMIT
            } else if route.path.ends_with("/upload") {
                PLUGIN_UPLOAD_BODY_LIMIT
            } else if route.path.ends_with("/messages") {
                MESSAGE_BODY_LIMIT
            } else {
                DEFAULT_BODY_LIMIT
            };
            assert_eq!(body_limit_for(route.path), expected, "{}", route.path);
        }
    }

    /// panic → 500 + `{"detail":{"code":"internal",...}}`，且 panic 内容不出网。
    #[tokio::test]
    async fn panic_becomes_500_with_internal_detail() {
        async fn boom() {
            panic!("测试 panic：这段内容不能进响应体");
        }

        let app = harden(Router::new().route("/boom", get(boom)));

        let response = app
            .oneshot(Request::builder().uri("/boom").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "detail": { "code": "internal", "message": "服务内部错误" }
            })
        );
        assert!(
            !String::from_utf8_lossy(&body).contains("测试 panic"),
            "panic 内容不应出现在响应体: {}",
            String::from_utf8_lossy(&body)
        );
    }
}

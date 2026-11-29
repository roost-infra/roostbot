//! HTTP 中间件：RED（`http_requests_total` / `http_request_duration_seconds`）+
//! in-flight + 响应字节。
//!
//! # route 模板化（基数红线的实现）
//!
//! label 取自 axum 的 [`MatchedPath`] 扩展——它由路由表写入，值是**注册时的模板**
//! （`/api/v1/threads/{thread_id}`），不是请求里那串真实 UUID。中间件用
//! `Router::layer` 挂在**路由之后**，所以每个请求都能拿到它；拿不到时（例如
//! fallback，不进这个中间件）退化成常量 `unmatched`，绝不回退到原始 URI。
//!
//! # SSE 例外
//!
//! 以 `/events` 结尾的路由是长连接（可能几小时），**不计入
//! `http_request_duration_seconds`**，否则 p95/p99 会被长连接拉爆。它们仍然计
//! `http_requests_total` 与 in-flight；连接本身的指标在 [`crate::sse`] 里。
//!
//! # 层位置
//!
//! 这个中间件由 `roostbot-api` 挂在**最外层**（在 `CatchPanic` 之外），所以 panic
//! 兜出来的 500 也会被计进 `status`；路由不匹配的 404 不进这里（`Router::layer`
//! 只包已匹配的路由）。

use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http_body::Body;

use crate::metrics::Telemetry;

/// 拿不到 `MatchedPath` 时的兜底 route（固定字符串，不是原始 URI）。
pub const UNMATCHED_ROUTE: &str = "unmatched";

/// 是否是 SSE 长连接路由（与 `roostbot-api::router::is_timeout_excluded` 同一条规则）。
#[must_use]
pub fn is_sse_route(route: &str) -> bool {
    let route = route.trim_end_matches('/');
    route.ends_with("/events") || route.ends_with("/stream") || route.ends_with("/watch")
}

/// `axum` 中间件：记录 HTTP RED 指标。
///
/// 用法（在 `roostbot-api` 的 `router` 里；层必须在 `with_state` 之后、最外层）：
///
/// ```ignore
/// let telemetry = state.telemetry.clone();
/// app.layer(axum::middleware::from_fn_with_state(
///     telemetry,
///     roostbot_telemetry::http::track,
/// ));
/// ```
pub async fn track(State(telemetry): State<Telemetry>, request: Request, next: Next) -> Response {
    // `MatchedPath` 在路由之后一定存在；没有就说明没走路由（理论上到这之前已 404）。
    let route = request.extensions().get::<MatchedPath>().map_or_else(
        || UNMATCHED_ROUTE.to_owned(),
        |path| path.as_str().to_owned(),
    );
    let method = request.method().as_str().to_owned();
    let sse = is_sse_route(&route);

    telemetry.http_in_flight_inc(&route);
    let started = Instant::now();
    let response = next.run(request).await;
    telemetry.http_in_flight_dec(&route);

    let status = response.status().as_u16();
    telemetry.http_request(&route, &method, status);

    if !sse {
        telemetry.http_request_duration(&route, &method, started.elapsed().as_secs_f64());
        // 只有已知长度的响应才记字节：chunked / SSE 没有 Content-Length，
        // 也不该为了一批可选指标去把 body 收完（那会把流式响应变成缓冲）。
        if let Some(exact) = response.body().size_hint().exact() {
            telemetry.http_response_bytes(&route, exact);
        }
    }

    response
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    use super::*;
    use crate::metrics::tests::{render, test_telemetry};

    fn app(telemetry: Telemetry) -> Router {
        Router::new()
            .route("/api/v1/threads/{thread_id}", get(|| async { "ok" }))
            .route(
                "/api/v1/threads/{thread_id}/events",
                get(|| async { "sse" }),
            )
            .layer(axum::middleware::from_fn_with_state(telemetry, track))
    }

    async fn send(app: &Router, uri: &str) -> StatusCode {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("请求"),
            )
            .await
            .expect("响应");
        response.status()
    }

    /// 真实 UUID 进请求，label 必须是注册时的模板。
    #[tokio::test]
    async fn route_label_is_the_template_not_the_real_id() {
        let (telemetry, registry, _provider) = test_telemetry();
        let app = app(telemetry);
        let real_id = "0199c9f0-1234-7abc-9def-000000000001";
        assert_eq!(
            send(&app, &format!("/api/v1/threads/{real_id}")).await,
            StatusCode::OK
        );

        let text = render(&registry);
        assert!(
            text.contains("route=\"/api/v1/threads/{thread_id}\""),
            "route 必须是模板: {text}"
        );
        assert!(!text.contains(real_id), "真实 id 绝不能进 label: {text}");
        assert!(
            text.contains("http_requests_total{method=\"GET\",route=\"/api/v1/threads/{thread_id}\",status=\"200\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("http_request_duration_seconds_count{method=\"GET\",route=\"/api/v1/threads/{thread_id}\"} 1"),
            "{text}"
        );
    }

    /// SSE 路由：计请求数，但**不**计耗时（否则 p95 被长连接拉爆）。
    #[tokio::test]
    async fn sse_routes_are_excluded_from_the_duration_histogram() {
        let (telemetry, registry, _provider) = test_telemetry();
        let app = app(telemetry);
        assert_eq!(
            send(
                &app,
                "/api/v1/threads/0199c9f0-1234-7abc-9def-000000000001/events"
            )
            .await,
            StatusCode::OK
        );
        let text = render(&registry);
        assert!(
            text.contains("route=\"/api/v1/threads/{thread_id}/events\""),
            "{text}"
        );
        assert!(
            text.contains("http_requests_total{method=\"GET\",route=\"/api/v1/threads/{thread_id}/events\",status=\"200\"} 1"),
            "{text}"
        );
        assert!(
            !text.contains("http_request_duration_seconds_count{method=\"GET\",route=\"/api/v1/threads/{thread_id}/events\"}"),
            "SSE 不能进耗时直方图: {text}"
        );
    }

    /// 未配置时中间件是 no-op：不 panic、不写任何指标。
    #[tokio::test]
    async fn disabled_telemetry_middleware_is_a_noop() {
        let app = app(Telemetry::disabled());
        assert_eq!(
            send(&app, "/api/v1/threads/0199c9f0-1234-7abc-9def-000000000002").await,
            StatusCode::OK
        );
    }

    #[test]
    fn sse_route_detection_matches_the_api_rule() {
        assert!(is_sse_route("/api/v1/threads/{thread_id}/events"));
        assert!(is_sse_route("/api/v1/threads/{thread_id}/events/"));
        // issue #203：这三条也是 SSE 长连接，不能把连接寿命画进耗时直方图。
        assert!(is_sse_route("/api/v1/threads/{thread_id}/messages/stream"));
        assert!(is_sse_route("/api/v1/threads/{thread_id}/stream"));
        assert!(is_sse_route("/api/v1/threads/{thread_id}/watch"));
        assert!(is_sse_route("/api/v1/bots/messages/stream"));
        assert!(is_sse_route("/api/v1/rooms/{room_id}/stream"));
        assert!(!is_sse_route("/api/v1/threads/{thread_id}"));
        assert!(!is_sse_route("/health"));
    }

    /// in-flight 在请求结束后回到 0（不是泄漏的 +1）。
    #[tokio::test]
    async fn in_flight_returns_to_zero() {
        let (telemetry, registry, _provider) = test_telemetry();
        let app = app(telemetry);
        let _ = send(&app, "/api/v1/threads/0199c9f0-1234-7abc-9def-000000000003").await;
        let text = render(&registry);
        assert!(
            text.contains("http_requests_in_flight{route=\"/api/v1/threads/{thread_id}\"} 0"),
            "{text}"
        );
    }

    /// 响应字节：body 长度已知时计入（`"ok"` = 2 字节）。
    #[tokio::test]
    async fn response_bytes_are_recorded_when_known() {
        let (telemetry, registry, _provider) = test_telemetry();
        let app = app(telemetry);
        let _ = send(&app, "/api/v1/threads/0199c9f0-1234-7abc-9def-000000000004").await;
        let text = render(&registry);
        assert!(
            text.contains("http_response_bytes_total{route=\"/api/v1/threads/{thread_id}\"} 2"),
            "{text}"
        );
    }
}

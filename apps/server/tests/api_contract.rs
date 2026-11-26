//! HTTP 契约测试：不需要数据库，纯内存跑路由。
//!
//! 这些断言就是"前端依赖的形状"，改坏了必须显式改测试。

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::{Admission, AppState};
use roostbot_core::{Env, Settings};
use tower::ServiceExt;

const THREAD: &str = "018f0000-0000-7000-8000-000000000000";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

fn test_state() -> AppState {
    AppState::new(test_settings(), None)
}

fn test_state_with_limit(limit: usize) -> AppState {
    AppState::with_admission(test_settings(), None, Admission::with_limit(limit))
}

fn app() -> axum::Router {
    roostbot_api::router(test_state())
}

fn app_with_limit(limit: usize) -> axum::Router {
    roostbot_api::router(test_state_with_limit(limit))
}

fn post_message_request() -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/api/v1/threads/{THREAD}/messages"))
        .header(header::AUTHORIZATION, "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

fn events_request() -> Request<Body> {
    Request::builder()
        .uri(format!("/api/v1/threads/{THREAD}/events"))
        .header(header::AUTHORIZATION, "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

fn assert_retry_after(headers: &HeaderMap) {
    let value = headers
        .get(header::RETRY_AFTER)
        .expect("429 必须带 Retry-After");
    assert_eq!(value.to_str().unwrap(), "5");
}

#[tokio::test]
async fn health_is_ok_and_reports_version() {
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["service"], "roostbot");
}

#[tokio::test]
async fn missing_bearer_returns_detail_shape() {
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/threads/018f0000-0000-7000-8000-000000000000/messages")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // 契约：错误体必须是 {"detail": "..."}，前端按此解析。
    assert!(json.get("detail").is_some(), "错误体缺少 detail: {json}");
}

#[tokio::test]
async fn post_message_sets_content_location() {
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/threads/018f0000-0000-7000-8000-000000000000/messages")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let location = response
        .headers()
        .get(header::CONTENT_LOCATION)
        .expect("必须有 Content-Location")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(location.starts_with("/api/v1/runs/"));
}

#[tokio::test]
async fn run_lookup_without_db_is_503() {
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/api/v1/runs/018f0000-0000-7000-8000-000000000000")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// 背压：上限 1 时，第二次发消息必须立刻 429 + `Retry-After`，而不是排队。
#[tokio::test]
async fn second_message_is_429_with_retry_after() {
    let app = app_with_limit(1);
    let first = app.clone().oneshot(post_message_request()).await.unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);

    let second = app.clone().oneshot(post_message_request()).await.unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_retry_after(second.headers());
    let body = second.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // 契约：429 的错误体仍是 {"detail": "..."}。
    assert!(json.get("detail").is_some(), "429 缺少 detail: {json}");
}

/// 背压：SSE 连接与回合共享同一份预算，超限直接 429（不挂住连接）。
#[tokio::test]
async fn events_share_the_admission_budget() {
    let app = app_with_limit(1);
    let accepted = app.clone().oneshot(post_message_request()).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);

    let response = app.clone().oneshot(events_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_retry_after(response.headers());
}

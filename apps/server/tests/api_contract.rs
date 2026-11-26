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

/// 端到端：POST 起一个真回合 → 从 SSE 看到完整事件序列。
///
/// 这条测试覆盖的正是"loop 接进 API"这件事：准入 → 起跑 → 事件扇出 → 终态。
#[tokio::test]
async fn post_then_stream_sees_the_whole_turn() {
    let app = app();

    // 1) 起回合，拿到 run_id
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{THREAD}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"你好"}"#))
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
    let run_id = location
        .rsplit('/')
        .next()
        .expect("location 末尾是 run_id")
        .to_owned();

    // 2) 订阅 SSE，读到流自然结束
    let stream_response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/threads/{THREAD}/events?run_id={run_id}"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_response.status(), StatusCode::OK);

    let body = stream_response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("event: turn_started"),
        "缺少 turn_started：{text}"
    );
    assert!(text.contains("event: item_started"), "缺少 item_started");
    assert!(text.contains("event: item_delta"), "缺少 item_delta");
    assert!(
        text.contains("event: item_completed"),
        "缺少 item_completed"
    );
    assert!(
        text.contains("event: turn_completed"),
        "缺少 turn_completed"
    );
    // 游标形状：run:<run_id>#<seq>
    assert!(
        text.contains(&format!("id: run:{run_id}#1")),
        "游标格式不对"
    );
    // 内容来自脚本模型
    assert!(text.contains("收到：你好"), "正文没进 item");
}

/// 未知 run 的流应当 404，而不是挂住。
#[tokio::test]
async fn streaming_unknown_run_is_404() {
    let response = app()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/threads/{THREAD}/events?run_id=018f0000-0000-7000-8000-00000000dead"
                ))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// 回合结束后仍可回放：`after` 游标只返回之后的帧。
#[tokio::test]
async fn replay_after_cursor_returns_only_the_tail() {
    let app = app();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{THREAD}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let run_id = response
        .headers()
        .get(header::CONTENT_LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();

    // 等回合跑完（脚本模型是瞬时的，给 200ms 足够）
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/threads/{THREAD}/events?run_id={run_id}&after=1"
                ))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    // 第 1 帧（turn_started）被跳过
    assert!(
        !text.contains("event: turn_started"),
        "after=1 不该回放第 1 帧"
    );
    assert!(text.contains("event: item_delta"), "应回放后续帧");
    assert!(text.contains("event: turn_completed"));
}

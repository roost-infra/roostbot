//! HTTP 契约测试：不需要数据库，纯内存跑路由。
//!
//! 这些断言就是"前端依赖的形状"，改坏了必须显式改测试。

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{Admission, AppState};
use roostbot_core::{Env, Settings};
use tower::ServiceExt;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::message::Role;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_core::ThreadId;
use roostbot_protocol::TurnStatus;
use roostbot_store::MemoryThreadStore;

const THREAD: &str = "018f0000-0000-7000-8000-000000000000";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        // 这些测试不碰工作区；给个临时目录当 data_dir 只为满足构造。
        data_dir: std::env::temp_dir().join("roostbot-test-data"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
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

fn post_message_request_for(thread: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/api/v1/threads/{thread}/messages"))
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

// ---------------------------------------------------------------- 多轮对话

fn thread_id() -> ThreadId {
    THREAD.parse().expect("THREAD 是合法 UUID")
}

async fn post_message(app: &axum::Router, thread: &str, message: &str) -> Response {
    let body = serde_json::json!({ "message": message }).to_string();
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{thread}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// 等后台回合真正写完终态（内存存储里 turn.status 不再是 running）。
async fn wait_for_finished_turns(state: &AppState, thread_id: ThreadId, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let finished = state
            .stores
            .thread
            .load(thread_id)
            .await
            .map(|stored| {
                stored
                    .turns
                    .iter()
                    .filter(|turn| turn.status != TurnStatus::Running)
                    .count()
            })
            .unwrap_or(0);
        if finished >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "回合未在 5s 内结束（已完成 {finished} 个）"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 记录每次 `ModelRequest`，并按最后一条 user 消息回声。
#[derive(Debug, Default)]
struct RecordingModel {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl RecordingModel {
    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("锁未被毒化").clone()
    }
}

#[async_trait]
impl Model for RecordingModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.requests
            .lock()
            .expect("锁未被毒化")
            .push(request.clone());
        let prompt = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map_or("", |message| message.content.as_str());
        Ok(ModelResponse {
            text: Some(format!("回答：{prompt}")),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 3,
                ..Usage::default()
            },
            ..ModelResponse::default()
        })
    }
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

/// 没配数据库（内存模式）是**正常状态**：ready 必须 200 且标明 store=memory。
#[tokio::test]
async fn ready_in_memory_mode_is_ready() {
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({ "status": "ready", "store": "memory" })
    );
}

/// 请求体超过消息路由的 32 MiB 上限时由 DefaultBodyLimit 直接 413，不进 handler。
///
/// 上限在 `roostbot-api::router::MESSAGE_BODY_LIMIT`（图片上下文把整条消息
/// 放宽到 32 MiB）；这里用「上限 + 1」而不是固定 2 MiB，避免两处数字漂移。
#[tokio::test]
async fn oversized_json_body_is_413() {
    let over = roostbot_api::router::MESSAGE_BODY_LIMIT + 1;
    let payload = format!(r#"{{"message":"{}"}}"#, "a".repeat(over));
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{THREAD}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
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

/// 背压：上限 1 时，第二条消息必须立刻 429 + `Retry-After`，而不是排队。
///
/// 注意：第二条发到**另一个线程**——同一线程的第二个回合现在会走收件箱
/// （T9：`mode=auto` → steer，202），不会消耗新的回合槽，也就撞不上全局背压。
#[tokio::test]
async fn second_message_is_429_with_retry_after() {
    let app = app_with_limit(1);
    let first = app.clone().oneshot(post_message_request()).await.unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);

    let second = app
        .clone()
        .oneshot(post_message_request_for(
            "018f0000-0000-7000-8000-0000000000aa",
        ))
        .await
        .unwrap();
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

// ---------------------------------------------------- 多轮历史（端到端）

/// 最关键的一条：第二轮请求的 messages 里必须同时有第一轮的 user 与 assistant。
#[tokio::test]
async fn second_turn_sees_first_turn() {
    let store = Arc::new(MemoryThreadStore::new());
    let model = Arc::new(RecordingModel::default());
    let state = AppState::with_components(
        test_settings(),
        None,
        Admission::with_limit(4),
        store,
        model.clone(),
    );
    let app = roostbot_api::router(state.clone());

    let first = post_message(&app, THREAD, "你好").await;
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    wait_for_finished_turns(&state, thread_id(), 1).await;

    let second = post_message(&app, THREAD, "再说一次").await;
    assert_eq!(second.status(), StatusCode::ACCEPTED);
    wait_for_finished_turns(&state, thread_id(), 2).await;

    let requests = model.requests();
    assert_eq!(requests.len(), 2, "每个回合各调用一次模型");

    let messages = &requests[1].messages;
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::User && message.content == "你好"),
        "第二轮看不到第一轮的 user：{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.content == "回答：你好"),
        "第二轮看不到第一轮的 assistant：{messages:?}"
    );
    let last = messages.last().expect("至少有一条消息");
    assert_eq!(last.role, Role::User);
    assert_eq!(last.content, "再说一次", "本轮提问必须在末尾");
}

/// `GET /threads/{id}` 返回两轮 item，且顺序与 position 一致。
#[tokio::test]
async fn get_thread_returns_items_in_order() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());

    assert_eq!(
        post_message(&app, THREAD, "你好").await.status(),
        StatusCode::ACCEPTED
    );
    wait_for_finished_turns(&state, thread_id(), 1).await;
    assert_eq!(
        post_message(&app, THREAD, "再说一次").await.status(),
        StatusCode::ACCEPTED
    );
    wait_for_finished_turns(&state, thread_id(), 2).await;

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/threads/{THREAD}"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["thread"]["id"], THREAD);
    assert_eq!(json["turns"].as_array().unwrap().len(), 2);

    let all_items = json["items"].as_array().expect("items 必须是数组");
    // 会话 system（基础提示 + 技能清单）在对话 items 之前落一条；只对"对话"做
    // 精确断言，系统提示单独断言存在。
    let items: Vec<&serde_json::Value> = all_items
        .iter()
        .filter(|item| item["type"].as_str() != Some("system_message"))
        .collect();
    assert_eq!(items.len(), 4, "两轮各 user + agent_message");
    assert!(
        all_items
            .iter()
            .any(|item| item["type"].as_str() == Some("system_message")),
        "会话 system 必须存在"
    );
    let kinds: Vec<&str> = items
        .iter()
        .map(|item| item["type"].as_str().expect("item 必须有 type"))
        .collect();
    assert_eq!(
        kinds,
        [
            "user_message",
            "agent_message",
            "user_message",
            "agent_message"
        ],
        "items 必须按 position 升序"
    );
    assert_eq!(items[0]["text"], "你好");
    assert_eq!(items[1]["text"], "收到：你好");
    assert_eq!(items[2]["text"], "再说一次");
    assert_eq!(items[3]["text"], "收到：再说一次");
}

/// 未知线程读历史是 404，不能造一个空线程。
#[tokio::test]
async fn get_unknown_thread_is_404() {
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/api/v1/threads/018f0000-0000-7000-8000-0000000000ff")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json.get("detail").is_some(), "错误体缺少 detail: {json}");
}

/// 同线程已有在跑的回合时，第二个 POST **不再 409**：进收件箱并 202
/// `{inbox_id, disposition}`（T9：steering / queue / interrupt）。
#[tokio::test]
async fn second_post_on_busy_thread_is_steered_into_the_inbox() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());

    // 先把线程占住（模拟一个正在跑的回合）。
    let thread_id = THREAD.parse::<roostbot_core::ThreadId>().unwrap();
    state
        .stores
        .thread
        .create(
            roostbot_protocol::Thread {
                id: thread_id,
                workspace_id: roostbot_core::WorkspaceId::default(),
                title: None,
                parent_thread_id: None,
                bot_id: None,
                settings: roostbot_protocol::item::ThreadSettings::default(),
                updated_at: String::new(),
            },
            "user-test-token",
        )
        .await
        .unwrap();
    state
        .stores
        .thread
        .begin_run(thread_id, roostbot_core::RunId::now())
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{THREAD}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"再来一条"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "回合在跑时不该再回 409"
    );
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    let json: serde_json::Value = serde_json::from_str(&body).expect("202 的 body 是 JSON");
    assert_eq!(json["disposition"], "steered");
    assert!(json["inbox_id"].is_string(), "202 必须回 inbox_id：{body}");

    let pending = state.stores.inbox.list_pending(thread_id).await.unwrap();
    assert_eq!(pending.len(), 1, "消息必须进了收件箱");
    assert_eq!(pending[0].content, "再来一条");
}

// ------------------------------------------------- 排队的文件评论进 chat（#198）

/// 排在该线程上的文件评论，会在该线程**下一次** send 的模型请求里出现；
/// 送过一次就不再出现（`delivery = sent`），而且它只在这一轮（不落 items）。
#[tokio::test]
async fn a_queued_comment_rides_the_next_send() {
    let store = Arc::new(MemoryThreadStore::new());
    let model = Arc::new(RecordingModel::default());
    let state = AppState::with_components(
        test_settings(),
        None,
        Admission::with_limit(4),
        store,
        model.clone(),
    );
    let app = roostbot_api::router(state.clone());

    // 先把线程建出来（评论要排到它上面，线程归属要能查到）。
    assert_eq!(
        post_message(&app, THREAD, "你好").await.status(),
        StatusCode::ACCEPTED
    );
    wait_for_finished_turns(&state, thread_id(), 1).await;

    // 一个制品 + 一条排到这个线程的评论（带锚点：位置与引用都要进上下文）。
    let artifact_id = uuid::Uuid::now_v7();
    state
        .stores
        .artifact
        .create(roostbot_store::NewArtifact {
            id: artifact_id,
            workspace_id: uuid::Uuid::now_v7(),
            path: "reports/光模块.md".to_owned(),
            name: "光模块.md".to_owned(),
            title: Some("光模块".to_owned()),
            label: None,
            keep_updated: false,
            origin_thread_id: None,
        })
        .await
        .expect("内存制品存储建种子失败");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/artifacts/{artifact_id}/comments"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "body": "这一行改成 2027",
                        "anchor": {
                            "kind": "block",
                            "lines": "14-15",
                            "label": "需求",
                            "quote": "光模块需求翻倍"
                        },
                        "delivery": "queued",
                        "thread_id": THREAD,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // 下一次 send：模型请求里要带这条评论。
    assert_eq!(
        post_message(&app, THREAD, "按评论改").await.status(),
        StatusCode::ACCEPTED
    );
    wait_for_finished_turns(&state, thread_id(), 2).await;

    let requests = model.requests();
    assert_eq!(requests.len(), 2, "两个回合各一次模型调用");
    let second = requests[1]
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n----\n");
    assert!(
        second.contains("[File comments]"),
        "第二轮请求里没有评论块：{second}"
    );
    for expected in [
        "reports/光模块.md",
        "源码第 14-15 行",
        "锚点: 需求",
        "引用: 光模块需求翻倍",
        "用户原话: 这一行改成 2027",
    ] {
        assert!(second.contains(expected), "评论块缺少 {expected}：{second}");
    }
    let first = requests[0]
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n----\n");
    assert!(
        !first.contains("[File comments]"),
        "评论是之后才排上的，第一轮不该有：{first}"
    );

    // 评论已经送过：队列清空、状态是 sent。
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/artifacts/threads/{THREAD}/queued-comments"
                ))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["comments"].as_array().map(Vec::len),
        Some(0),
        "送过的评论还在队列里：{json}"
    );

    // 再发一次：不该重复带同一批评论（也不该落在历史里）。
    assert_eq!(
        post_message(&app, THREAD, "再问一句").await.status(),
        StatusCode::ACCEPTED
    );
    wait_for_finished_turns(&state, thread_id(), 3).await;
    let requests = model.requests();
    // 只看 **user 消息**：`RecordingModel` 会把最后一条 user 消息原样回声成
    // assistant 文本，于是第二轮那条临时评论块会以"模型复述"的形式落进历史
    // （这是回声模型的产物，不是重复注入）。真正要断言的是"没有再注入一次"。
    let third_user = requests[2]
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n----\n");
    assert!(
        !third_user.contains("[File comments]"),
        "同一条评论被带了第二次：{third_user}"
    );
}

// ------------------------------------------ 点名评论随 send 投递（#239 "立即发送"）

/// 原样 POST 一条 send body（点名评论的几个字段要分别构造）。
async fn post_message_raw(app: &axum::Router, thread: &str, body: serde_json::Value) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{thread}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// 前端"立即发送"：评论先以 `note` 落库，再随这次 send 点名投递。
/// 模型请求里要出现评论块与阅读位置，评论置 `sent`，队列清空。
#[tokio::test]
async fn named_comments_ride_the_send_that_names_them() {
    let store = Arc::new(MemoryThreadStore::new());
    let model = Arc::new(RecordingModel::default());
    let state = AppState::with_components(
        test_settings(),
        None,
        Admission::with_limit(4),
        store,
        model.clone(),
    );
    let app = roostbot_api::router(state.clone());

    // 先把线程建出来（"立即发送"只走开新回合的路径）。
    assert_eq!(
        post_message(&app, THREAD, "你好").await.status(),
        StatusCode::ACCEPTED
    );
    wait_for_finished_turns(&state, thread_id(), 1).await;

    let artifact_id = uuid::Uuid::now_v7();
    state
        .stores
        .artifact
        .create(roostbot_store::NewArtifact {
            id: artifact_id,
            workspace_id: uuid::Uuid::now_v7(),
            path: "reports/光模块.md".to_owned(),
            name: "光模块.md".to_owned(),
            title: None,
            label: None,
            keep_updated: false,
            origin_thread_id: None,
        })
        .await
        .expect("内存制品存储建种子失败");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/artifacts/{artifact_id}/comments"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "body": "第 3 行改成 2027", "delivery": "note" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(created["delivery"], "note", "先以 note 落库: {created}");
    let comment_id = created["id"].as_str().expect("评论有 id").to_owned();

    let response = post_message_raw(
        &app,
        THREAD,
        serde_json::json!({
            "message": "按评论改",
            "artifact_comment_ids": [comment_id],
            "reading": "file",
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    wait_for_finished_turns(&state, thread_id(), 2).await;

    let requests = model.requests();
    assert_eq!(requests.len(), 2, "两个回合各一次模型调用");
    let second = requests[1]
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n----\n");
    for expected in [
        "[File comments]",
        "reports/光模块.md",
        "用户原话: 第 3 行改成 2027",
        "用户发送这批评论时在文件旁阅读",
    ] {
        assert!(
            second.contains(expected),
            "点名投递缺少 {expected}：{second}"
        );
    }

    // 送过就是 sent，队列不再有它。
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/artifacts/threads/{THREAD}/queued-comments"
                ))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let queued: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        queued["comments"].as_array().map(Vec::len),
        Some(0),
        "点名送过的评论还在队列里：{queued}"
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/artifacts/{artifact_id}/comments"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let listed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(listed["comments"][0]["delivery"], "sent");
}

/// 线程在跑时带评论的 send → 409 `comments_unavailable`（收件箱存不下评论）。
#[tokio::test]
async fn named_comments_are_refused_while_a_turn_runs() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());

    let thread_id = thread_id();
    state
        .stores
        .thread
        .create(
            roostbot_protocol::Thread {
                id: thread_id,
                workspace_id: roostbot_core::WorkspaceId::default(),
                title: None,
                parent_thread_id: None,
                bot_id: None,
                settings: roostbot_protocol::item::ThreadSettings::default(),
                updated_at: String::new(),
            },
            "user-test-token",
        )
        .await
        .unwrap();
    state
        .stores
        .thread
        .begin_run(thread_id, roostbot_core::RunId::now())
        .await
        .unwrap();

    let response = post_message_raw(
        &app,
        THREAD,
        serde_json::json!({
            "message": "带评论",
            "artifact_comment_ids": [uuid::Uuid::now_v7().to_string()],
            "reading": "chat",
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["detail"]["code"], "comments_unavailable");
}

/// 点名评论的字段校验：缺 reading / 非法 reading / 非法 id 都在准入前 400。
#[tokio::test]
async fn named_comment_fields_are_validated() {
    let app = roostbot_api::router(test_state());
    let cases = [
        (
            serde_json::json!({ "message": "x", "artifact_comment_ids": [uuid::Uuid::now_v7()] }),
            "reading_required",
        ),
        (
            serde_json::json!({
                "message": "x",
                "artifact_comment_ids": [uuid::Uuid::now_v7()],
                "reading": "auto",
            }),
            "invalid_reading",
        ),
        (
            serde_json::json!({
                "message": "x",
                "artifact_comment_ids": ["not-a-uuid"],
                "reading": "chat",
            }),
            "invalid_comment_id",
        ),
    ];
    for (body, code) in cases {
        let response = post_message_raw(&app, THREAD, body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["detail"]["code"], code);
    }
}

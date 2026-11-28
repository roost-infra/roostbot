//! 批次 3.5 契约测试：线程生命周期（CRUD / interrupt / 反馈 / 状态 / 分享 /
//! 已读 / 定时唤醒 / liveness）。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储；模型目录注入
//! `dev_echo`，模型工厂可注入会阻塞的假模型（interrupt 真的停）。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::message::ToolCall;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::{Admission, AppState, EchoModel, ModelCatalog, router};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId};
use roostbot_store::{NewWakeup, WakeupStatus};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";

fn settings(data_dir: PathBuf) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        data_dir,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        Self::with_model(Arc::new(EchoModel))
    }

    fn with_model(model: Arc<dyn Model>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let state = AppState::builder(settings(dir.path().to_path_buf()), None)
            .with_admission(Admission::with_limit(8))
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
        }
    }

    async fn raw(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let body = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response: Response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(body.map_or_else(Body::empty, Body::from))
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let (status, headers, bytes) = self.raw(method, uri, token, body).await;
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                panic!(
                    "响应体必须是 JSON: {err}；body={}",
                    String::from_utf8_lossy(&bytes)
                )
            })
        };
        (status, headers, json)
    }

    async fn create_thread(&self, token: &str, title: &str) -> Value {
        let (status, headers, body) = self
            .send(
                "POST",
                "/api/v1/threads",
                token,
                Some(json!({ "title": title })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建线程失败: {body}");
        let location = headers
            .get(header::CONTENT_LOCATION)
            .expect("201 必须带 Content-Location")
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            location,
            format!("/api/v1/threads/{}", body["id"].as_str().unwrap())
        );
        body
    }

    async fn start_turn(&self, token: &str, thread_id: &str) -> (Value, TurnId) {
        let (status, _, body) = self
            .send(
                "POST",
                &format!("/api/v1/threads/{thread_id}/messages"),
                token,
                Some(json!({ "message": "hi" })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "起回合失败: {body}");
        let turn_id = body["turn_id"]
            .as_str()
            .expect("202 必须带 turn_id，interrupt 需要它")
            .parse::<TurnId>()
            .expect("turn_id 是合法 UUID");
        (body, turn_id)
    }
}

fn thread_id_of(thread: &Value) -> String {
    thread["id"].as_str().expect("thread 必须有 id").to_owned()
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

/// 每步阻塞 150ms、返回未知工具调用的模型：让回合跨多个步骤，
/// interrupt 在步骤边界被检查到（引擎的取消是检查点式的）。
#[derive(Debug, Clone, Copy)]
struct SlowLoopModel;

#[async_trait]
impl Model for SlowLoopModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: "wait-1".to_owned(),
                name: "wait".to_owned(),
                args: json!({}),
            }],
            ..ModelResponse::default()
        })
    }
}

/// 等 SSE 帧里的终态（`turn_completed`），返回其 status。
async fn wait_turn_completed(
    replay: Vec<roostbot_protocol::Frame>,
    mut rx: broadcast::Receiver<roostbot_protocol::Frame>,
) -> roostbot_protocol::TurnStatus {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut frames = replay;
    loop {
        if let Some(frame) = frames.first().cloned() {
            frames.remove(0);
            if let roostbot_protocol::Notification::TurnCompleted { status, .. } =
                frame.notification
            {
                return status;
            }
            continue;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "5s 内没有收到 turn_completed");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(frame)) => frames.push(frame),
            Ok(Err(err)) => panic!("订阅中断: {err}"),
            Err(err) => panic!("5s 内没有收到 turn_completed: {err}"),
        }
    }
}

async fn wait_run_status(
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    expected: roostbot_protocol::TurnStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let run = state
            .stores
            .thread
            .run_for_turn(thread_id, turn_id)
            .await
            .expect("查 turn → run");
        if run.is_some_and(|run| run.status == expected) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "5s 内 run 没有进入 {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_finished_turns(state: &AppState, thread_id: ThreadId, expected: usize) {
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
                    .filter(|turn| turn.status != roostbot_protocol::TurnStatus::Running)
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

// ---------------------------------------------------------------- 1. CRUD

#[tokio::test]
async fn create_thread_is_visible_only_to_its_owner() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "第一条").await;
    let id = thread_id_of(&thread);
    assert_eq!(thread["title"], "第一条");
    assert_eq!(thread["archived"], false);

    let (status, _, list) = harness.send("GET", "/api/v1/threads", ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["id"], id);

    // 别人的列表里没有；直接取也 404。
    let (_, _, other) = harness.send("GET", "/api/v1/threads", BOB, None).await;
    assert!(
        other["items"].as_array().unwrap().is_empty(),
        "不能列出别人的线程: {other}"
    );
    let (status, _, body) = harness
        .send("GET", &format!("/api/v1/threads/{id}"), BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code_of(&body), "thread_not_found");
}

#[tokio::test]
async fn thread_list_paginates_with_updated_at_cursor() {
    let harness = Harness::new();
    let first = harness.create_thread(ALICE, "一").await;
    let second = harness.create_thread(ALICE, "二").await;
    let third = harness.create_thread(ALICE, "三").await;
    let newest = thread_id_of(&third);
    let middle = thread_id_of(&second);
    let oldest = thread_id_of(&first);

    let (status, _, page1) = harness
        .send("GET", "/api/v1/threads?limit=2", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let items = page1["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "第一页应 2 条: {page1}");
    assert_eq!(items[0]["id"], newest);
    assert_eq!(items[1]["id"], middle);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("第一页必须带 next_cursor");
    assert!(cursor.contains(':'), "游标应编码 updated_at + id: {cursor}");

    let (status, _, page2) = harness
        .send(
            "GET",
            &format!("/api/v1/threads?limit=2&cursor={cursor}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let items = page2["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "第二页应 1 条: {page2}");
    assert_eq!(items[0]["id"], oldest);
    assert_eq!(page2["next_cursor"], Value::Null);
}

#[tokio::test]
async fn patch_title_and_archive_hides_from_default_list() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "旧标题").await;
    let id = thread_id_of(&thread);

    let (status, _, patched) = harness
        .send(
            "PATCH",
            &format!("/api/v1/threads/{id}"),
            ALICE,
            Some(json!({ "title": "新标题" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["title"], "新标题");

    let (status, _, archived) = harness
        .send(
            "PATCH",
            &format!("/api/v1/threads/{id}"),
            ALICE,
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(archived["archived"], true);

    let (_, _, default_list) = harness.send("GET", "/api/v1/threads", ALICE, None).await;
    assert!(
        default_list["items"].as_array().unwrap().is_empty(),
        "归档线程默认不返回: {default_list}"
    );
    let (status, _, archived_list) = harness
        .send("GET", "/api/v1/threads?archived=true", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(archived_list["items"].as_array().unwrap().len(), 1);

    // 取消归档后回到默认列表。
    let (status, _, _) = harness
        .send(
            "PATCH",
            &format!("/api/v1/threads/{id}"),
            ALICE,
            Some(json!({ "archived": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, default_list) = harness.send("GET", "/api/v1/threads", ALICE, None).await;
    assert_eq!(default_list["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn delete_thread_is_soft_and_hides_detail() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "要删").await;
    let id = thread_id_of(&thread);

    let (status, _, body) = harness
        .send("DELETE", &format!("/api/v1/threads/{id}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _, body) = harness
        .send("GET", &format!("/api/v1/threads/{id}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code_of(&body), "thread_not_found");
    let (_, _, list) = harness.send("GET", "/api/v1/threads", ALICE, None).await;
    assert!(list["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn delete_running_thread_conflicts_with_thread_busy() {
    let harness = Harness::with_model(Arc::new(SlowLoopModel));
    let thread = harness.create_thread(ALICE, "在跑").await;
    let id = thread_id_of(&thread);
    harness.start_turn(ALICE, &id).await;

    let (status, _, body) = harness
        .send("DELETE", &format!("/api/v1/threads/{id}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "thread_busy");
}

// ---------------------------------------------------------------- 2. 中断

#[tokio::test]
async fn interrupt_really_stops_the_run_and_is_idempotent() {
    let harness = Harness::with_model(Arc::new(SlowLoopModel));
    let thread = harness.create_thread(ALICE, "中断").await;
    let thread_id = thread_id_of(&thread);
    let (started, turn_id) = harness.start_turn(ALICE, &thread_id).await;
    let run_id = started["run_id"]
        .as_str()
        .unwrap()
        .parse::<RunId>()
        .unwrap();

    let subscription = harness
        .state
        .runs
        .subscribe(run_id, None)
        .expect("run 通道应存在");
    let (replay, rx) = (subscription.replay, subscription.live);

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/turns/{turn_id}/interrupt"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["state"], "cancelling");
    assert_eq!(body["run_id"], started["run_id"]);

    let terminal = wait_turn_completed(replay, rx).await;
    assert_eq!(
        terminal,
        roostbot_protocol::TurnStatus::Cancelled,
        "SSE 的 turn_completed 必须是 cancelled"
    );

    let thread_uuid = thread_id.parse::<ThreadId>().unwrap();
    wait_run_status(
        &harness.state,
        thread_uuid,
        turn_id,
        roostbot_protocol::TurnStatus::Cancelled,
    )
    .await;

    // 幂等：再打一次是 200 finished，不是 409。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/turns/{turn_id}/interrupt"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "finished");
    assert_eq!(body["status"], "cancelled");
}

#[tokio::test]
async fn interrupt_unknown_turn_is_404() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "空线程").await;
    let id = thread_id_of(&thread);
    let missing = TurnId::now();

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{id}/turns/{missing}/interrupt"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code_of(&body), "turn_not_found");
}

// ---------------------------------------------------------------- 3. 反馈

#[tokio::test]
async fn feedback_is_overwrite_not_conflict_and_delete_clears() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "反馈").await;
    let id = thread_id_of(&thread);
    let uri = format!("/api/v1/threads/{id}/feedback");

    let (status, _, body) = harness
        .send(
            "POST",
            &uri,
            ALICE,
            Some(json!({ "rating": "up", "comment": "不错" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rating"], "up");

    // 重复提交是覆盖，不是 409。
    let (status, _, body) = harness
        .send(
            "POST",
            &uri,
            ALICE,
            Some(json!({ "rating": "down", "comment": "再想想" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rating"], "down");
    assert_eq!(body["comment"], "再想想");

    let (status, _, body) = harness.send("GET", &uri, ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rating"], "down");

    // 非法 rating → 400 invalid_rating。
    let (status, _, body) = harness
        .send("POST", &uri, ALICE, Some(json!({ "rating": "meh" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code_of(&body), "invalid_rating");

    let (status, _, _) = harness.send("DELETE", &uri, ALICE, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, body) = harness.send("GET", &uri, ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({}), "删除后 GET 应为空对象: {body}");
}

// ---------------------------------------------------------------- 4. 状态 / 分享

#[tokio::test]
async fn status_reports_running_run_id_while_turn_is_in_flight() {
    let harness = Harness::with_model(Arc::new(SlowLoopModel));
    let thread = harness.create_thread(ALICE, "状态").await;
    let thread_id = thread_id_of(&thread);
    let (started, turn_id) = harness.start_turn(ALICE, &thread_id).await;

    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{thread_id}/status"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "running");
    assert_eq!(body["running_run_id"], started["run_id"]);
    assert!(body["item_count"].as_u64().unwrap() >= 1);
    assert!(body["last_activity_at"].is_string());

    // 收拾残局：中断并等终态，避免后台任务跨测试存活。
    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/turns/{turn_id}/interrupt"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    wait_run_status(
        &harness.state,
        thread_id.parse().unwrap(),
        turn_id,
        roostbot_protocol::TurnStatus::Cancelled,
    )
    .await;

    let (_, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{thread_id}/status"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(body["status"], "idle");
    assert!(body["running_run_id"].is_null());
}

#[tokio::test]
async fn share_is_idempotent_and_reuses_the_same_code() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "分享").await;
    let id = thread_id_of(&thread);
    let uri = format!("/api/v1/threads/{id}/share");

    // 未分享 → 200 + is_shared:false（A6：不是 404——前端把 404 当加载失败）。
    let (status, _, initial) = harness.send("GET", &uri, ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["is_shared"], false);
    assert_eq!(initial["share_token"], "");
    assert_eq!(initial["share_url"], "");
    assert_eq!(initial["permissions"]["allow_files"], false);

    let (status, _, first) = harness
        .send("POST", &uri, ALICE, Some(json!({ "is_shared": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let code = first["share_token"]
        .as_str()
        .expect("必须有 share_token")
        .to_owned();
    assert_eq!(first["is_shared"], true);
    // `share_url` 是页面路由（前端拼 origin 后复制），不是 API 路径。
    assert_eq!(first["share_url"], format!("/s/{code}"));
    assert!(!code.is_empty());

    let (status, _, second) = harness
        .send("POST", &uri, ALICE, Some(json!({ "is_shared": true })))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["share_token"], code, "第二次 POST 不能生成新码");

    let (status, _, got) = harness.send("GET", &uri, ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["is_shared"], true);
    assert_eq!(got["share_token"], code);

    // 撤销：is_shared:false，公开页立即 404。
    let (status, _, revoked) = harness
        .send("POST", &uri, ALICE, Some(json!({ "is_shared": false })))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revoked["is_shared"], false);
    assert_eq!(revoked["share_token"], "");
    let (status, _, _) = harness
        .send("GET", &format!("/api/v1/public/shared/{code}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "撤销后公开页必须 404");

    // 再分享：复用同一个 code。
    let (_, _, again) = harness
        .send("POST", &uri, ALICE, Some(json!({ "is_shared": true })))
        .await;
    assert_eq!(again["share_token"], code);

    // 别人的线程仍然 404（归属过滤不变）。
    let other = harness.create_thread(ALICE, "别人的").await;
    let (status, _, _) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{}/share", thread_id_of(&other)),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn seen_cursor_is_written_and_surfaces_in_list_and_status() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "已读").await;
    let id = thread_id_of(&thread);

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{id}/seen"),
            ALICE,
            Some(json!({ "last_seen_item_seq": 7 })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (_, _, list) = harness.send("GET", "/api/v1/threads", ALICE, None).await;
    assert_eq!(list["items"][0]["last_seen_item_seq"], 7);

    let (_, _, status_body) = harness
        .send("GET", &format!("/api/v1/threads/{id}/status"), ALICE, None)
        .await;
    assert_eq!(status_body["last_seen_item_seq"], 7);

    // 旧请求不能把游标拨回去。
    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{id}/seen"),
            ALICE,
            Some(json!({ "last_seen_item_seq": 3 })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, list) = harness.send("GET", "/api/v1/threads", ALICE, None).await;
    assert_eq!(list["items"][0]["last_seen_item_seq"], 7);
}

// ---------------------------------------------------------------- 5. 唤醒

async fn seed_wakeup(
    harness: &Harness,
    thread_id: &str,
    fire_at: String,
    prompt: &str,
) -> uuid::Uuid {
    let wakeup = NewWakeup {
        id: uuid::Uuid::now_v7(),
        thread_id: thread_id.parse().unwrap(),
        user_id: "user-alice-token".to_owned(),
        fire_at,
        prompt: prompt.to_owned(),
    };
    let stored = harness
        .state
        .stores
        .thread_meta
        .arm_wakeup(wakeup)
        .await
        .expect("种一条唤醒");
    stored.id
}

#[tokio::test]
async fn wakeups_list_and_cancel() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "唤醒").await;
    let id = thread_id_of(&thread);
    let future = "2099-01-01T00:00:00.000Z".to_owned();
    let first = seed_wakeup(&harness, &id, future.clone(), "明天看看").await;
    seed_wakeup(&harness, &id, future, "后天看看").await;

    let (status, _, body) = harness
        .send("GET", &format!("/api/v1/threads/{id}/wakeups"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["status"], "pending");
    assert!(items[0]["fire_at"].is_string());
    assert!(items[0]["prompt"].is_string());

    // 按 ids 取消一条。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{id}/wakeups/cancel"),
            ALICE,
            Some(json!({ "ids": [first.to_string()] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);

    // all 取消剩下的。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{id}/wakeups/cancel"),
            ALICE,
            Some(json!({ "all": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);

    let (_, _, body) = harness
        .send("GET", &format!("/api/v1/threads/{id}/wakeups"), ALICE, None)
        .await;
    for item in body["items"].as_array().unwrap() {
        assert_eq!(item["status"], "cancelled");
    }

    // 既没有 ids 也没有 all → 400。
    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{id}/wakeups/cancel"),
            ALICE,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn wakeup_sweep_fires_due_wakeup_into_a_turn() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "到期唤醒").await;
    let id = thread_id_of(&thread);
    let past = "2020-01-01T00:00:00.000Z".to_owned();
    seed_wakeup(&harness, &id, past, "该起来了").await;

    let fired = roostbot_api::thread_lifecycle::sweep_wakeups(&harness.state, 10)
        .await
        .expect("清扫唤醒");
    assert_eq!(fired, 1, "到期唤醒应起一个回合");

    let thread_uuid = id.parse::<ThreadId>().unwrap();
    wait_finished_turns(&harness.state, thread_uuid, 1).await;
    // 会话 system（基础提示 + 技能清单）现在也会落一条：计数只数"对话"两条，
    // 系统提示单独断言存在。这样 base prompt 内容变化不会反复改这条测试。
    let items = harness
        .state
        .stores
        .thread
        .load(thread_uuid)
        .await
        .unwrap()
        .items;
    let conversational = items
        .iter()
        .filter(|item| {
            !matches!(
                item.kind,
                roostbot_protocol::item::ItemKind::SystemMessage { .. }
            )
        })
        .count();
    assert_eq!(conversational, 2, "user_message + agent_message");
    assert!(
        items.iter().any(|item| matches!(
            item.kind,
            roostbot_protocol::item::ItemKind::SystemMessage { .. }
        )),
        "会话 system 必须存在（模型靠它知道自己的能力与记忆）"
    );

    let wakeups = harness
        .state
        .stores
        .thread_meta
        .list_wakeups(thread_uuid, "user-alice-token")
        .await
        .unwrap();
    assert_eq!(wakeups[0].status, WakeupStatus::Fired, "认领后必须标 fired");

    // 再扫一次不会重复起回合（已不是 pending）。
    assert_eq!(
        roostbot_api::thread_lifecycle::sweep_wakeups(&harness.state, 10)
            .await
            .unwrap(),
        0
    );
}

// ---------------------------------------------------------------- 6. 其他

#[tokio::test]
async fn market_watch_accepts_empty_list_shape() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "自选").await;
    let id = thread_id_of(&thread);
    let (status, _, body) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{id}/market-watch"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "symbols": [] }));
}

#[tokio::test]
async fn dispatches_liveness_shape() {
    let harness = Harness::new();
    let (status, _, body) = harness
        .send("GET", "/api/v1/threads/dispatches/liveness", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["alive"], true);
    assert!(body["workers"].is_number());
    assert!(body["now"].is_string());
}

#[tokio::test]
async fn cross_user_access_is_404_everywhere() {
    let harness = Harness::new();
    let thread = harness.create_thread(ALICE, "私有").await;
    let id = thread_id_of(&thread);
    let turn = TurnId::now();

    let checks = [
        ("GET", format!("/api/v1/threads/{id}"), None::<Value>),
        (
            "PATCH",
            format!("/api/v1/threads/{id}"),
            Some(json!({ "title": "x" })),
        ),
        ("DELETE", format!("/api/v1/threads/{id}"), None),
        ("GET", format!("/api/v1/threads/{id}/status"), None),
        ("GET", format!("/api/v1/threads/{id}/feedback"), None),
        (
            "POST",
            format!("/api/v1/threads/{id}/feedback"),
            Some(json!({ "rating": "up" })),
        ),
        ("GET", format!("/api/v1/threads/{id}/share"), None),
        ("POST", format!("/api/v1/threads/{id}/share"), None),
        (
            "POST",
            format!("/api/v1/threads/{id}/seen"),
            Some(json!({ "last_seen_item_seq": 1 })),
        ),
        ("GET", format!("/api/v1/threads/{id}/market-watch"), None),
        ("GET", format!("/api/v1/threads/{id}/wakeups"), None),
        (
            "POST",
            format!("/api/v1/threads/{id}/wakeups/cancel"),
            Some(json!({ "all": true })),
        ),
        (
            "POST",
            format!("/api/v1/threads/{id}/turns/{turn}/interrupt"),
            None,
        ),
    ];

    for (method, uri, body) in checks {
        let (status, _, body) = harness.send(method, &uri, BOB, body).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} {uri} 越权应 404: {body}"
        );
        assert_eq!(code_of(&body), "thread_not_found", "{method} {uri}");
    }
}

/// 侧栏按工作区分组：`?workspace_id=` 必须真的过滤，否则每个工作区下面都会
/// 列出全部对话（用户可见的 bug）。
#[tokio::test]
async fn list_threads_filters_by_workspace() {
    let harness = Harness::new();

    let (status, _, ws) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            ALICE,
            Some(json!({ "name": "分组A" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建工作区失败: {ws}");
    let ws_id = ws["id"].as_str().expect("工作区 id").to_owned();

    let (status, _, thread) = harness
        .send(
            "POST",
            "/api/v1/threads",
            ALICE,
            Some(json!({ "title": "A 的对话", "workspace_id": ws_id })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建线程失败: {thread}");
    let thread_id = thread_id_of(&thread);
    assert_eq!(thread["workspace_id"], ws_id, "{thread}");

    // 另一个线程落在 home（没带 workspace_id）。
    let home_thread = harness.create_thread(ALICE, "home 的对话").await;
    assert_ne!(thread_id_of(&home_thread), thread_id);

    let (status, _, list) = harness
        .send(
            "GET",
            &format!("/api/v1/threads?workspace_id={ws_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "只应列出该工作区的线程: {list}");
    assert_eq!(items[0]["id"], thread_id);

    // 空工作区 → 空列表，而不是全量。
    let (_, _, other_ws) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            ALICE,
            Some(json!({ "name": "分组B" })),
        )
        .await;
    let other_id = other_ws["id"].as_str().expect("工作区 id");
    let (_, _, empty) = harness
        .send(
            "GET",
            &format!("/api/v1/threads?workspace_id={other_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(empty["items"].as_array().map(Vec::len), Some(0), "{empty}");

    // 非法 uuid → 400，不静默退化成全量。
    let (status, _, bad) = harness
        .send(
            "GET",
            "/api/v1/threads?workspace_id=not-a-uuid",
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    assert_eq!(bad["detail"]["code"], "invalid_workspace_id", "{bad}");
}

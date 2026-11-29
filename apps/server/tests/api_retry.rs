//! issue #122 / ADR 0023：thread retry 的 HTTP 契约。
//!
//! 覆盖：
//! - `POST /threads/{id}/retry` → 202 + `Content-Location` + `{run_id, turn_id, retry_of}`；
//! - 新 turn **不复制** user item，旧 turn 历史不动；`runs.retry_of_turn_id` 落库；
//! - 409：`retry_stale` / `retry_not_failed` / `retry_no_run` / `retry_no_turn` /
//!   `retry_no_prompt` / `turn_in_progress`；404 归属；400 run_id；
//! - SSE：可重试的模型失败发 `event: retry`（带 recovery / 预算字段），
//!   紧跟着的 `turn_completed` 带 `recovery: "retry"`。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::{AppState, ModelCatalog};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::ThreadEvent;
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER: &str = "retry-owner-token";
const OTHER: &str = "retry-other-token";

const CATALOG: &str = r#"
{
  "default": "echo",
  "providers": {"local": {"base_url": "", "api_key_env": "UNUSED"}},
  "models": [
    {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}
"#;

/// 与 `auth::Principal` 的派生规则一致。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn settings(tag: &str) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join(format!("roostbot-retry-{tag}-{}", ThreadId::now())),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

struct Harness {
    app: axum::Router,
    state: AppState,
}

impl Harness {
    fn new(tag: &str, model: Arc<dyn Model>) -> Self {
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        let state = AppState::builder(settings(tag), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build();
        Self {
            app: roostbot_api::router(state.clone()),
            state,
        }
    }

    async fn post_retry(
        &self,
        token: &str,
        thread_id: ThreadId,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let response: Response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/v1/threads/{thread_id}/retry"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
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
            .to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, headers, body)
    }
}

/// 只回一句固定文本的模型（retry 回合用）。
#[derive(Debug)]
struct TextModel;

#[async_trait]
impl Model for TextModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(ModelResponse {
            text: Some("重试完成".to_owned()),
            ..ModelResponse::default()
        })
    }
}

/// 永远上游失败：触发引擎的 retry 帧。
#[derive(Debug)]
struct FailingModel;

#[async_trait]
impl Model for FailingModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Upstream("模拟连接超时".to_owned()))
    }
}

fn thread_row(id: ThreadId) -> Thread {
    Thread {
        id,
        workspace_id: WorkspaceId::default(),
        title: Some("retry".to_owned()),
        parent_thread_id: None,
        bot_id: None,
        settings: ThreadSettings::default(),
        updated_at: String::new(),
    }
}

/// 种一条历史：`status` 决定它是不是可重试的失败。
async fn seed_turn(
    state: &AppState,
    owner: &str,
    status: TurnStatus,
    with_prompt: bool,
) -> (ThreadId, RunId, TurnId) {
    let thread = ThreadId::now();
    state
        .stores
        .thread
        .create(thread_row(thread), owner)
        .await
        .expect("建线程");
    let run = RunId::now();
    let turn = TurnId::now();
    state
        .stores
        .thread
        .begin_run(thread, run)
        .await
        .expect("占住线程");
    state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnStarted(Turn {
                id: turn,
                thread_id: thread,
                run_id: run,
                index: 1,
                status: TurnStatus::Running,
            }),
        )
        .await
        .expect("写 turn");
    if with_prompt {
        state
            .stores
            .thread
            .append(
                thread,
                ThreadEvent::ItemUpserted {
                    run_id: run,
                    item: Item {
                        seq: None,
                        id: ItemId::now(),
                        turn_id: turn,
                        status: ItemStatus::Completed,
                        kind: ItemKind::UserMessage {
                            text: "写个报告".to_owned(),
                            images: Vec::new(),
                        },
                    },
                },
            )
            .await
            .expect("写 user item");
    }
    state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnFinished {
                run_id: run,
                turn_id: turn,
                status,
                usage: None,
            },
        )
        .await
        .expect("收口");
    (thread, run, turn)
}

async fn poll_until<T, F, Fut>(mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(tokio::time::Instant::now() < deadline, "等条件成立超时");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------- 成功路径

#[tokio::test]
async fn retry_starts_a_new_turn_without_duplicating_the_user_message() {
    let harness = Harness::new("ok", Arc::new(TextModel));
    let owner = user_id(OWNER);
    let (thread, failed_run, failed_turn) =
        seed_turn(&harness.state, &owner, TurnStatus::Failed, true).await;

    let (status, headers, body) = harness
        .post_retry(OWNER, thread, json!({ "run_id": failed_run.to_string() }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["retry_of"], json!(failed_turn.to_string()));
    let run_id: RunId = body["run_id"]
        .as_str()
        .expect("响应体带 run_id")
        .parse()
        .expect("run_id 是 UUID");
    let turn_id: TurnId = body["turn_id"]
        .as_str()
        .expect("响应体带 turn_id")
        .parse()
        .expect("turn_id 是 UUID");
    assert_ne!(turn_id, failed_turn, "retry 必须新开 turn");
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .expect("必须有 Content-Location")
            .to_str()
            .unwrap(),
        format!("/api/v1/runs/{run_id}")
    );

    // 等续跑回合完成，并断言账本关系。
    poll_until(|| async {
        matches!(
            harness.state.stores.thread.latest_run(thread).await,
            Ok(Some(latest)) if latest.run_id == run_id && latest.status == TurnStatus::Completed
        )
        .then_some(())
    })
    .await;
    let latest = harness
        .state
        .stores
        .thread
        .latest_run(thread)
        .await
        .expect("读最新 run")
        .expect("有 run");
    assert_eq!(latest.run_id, run_id);
    assert_eq!(latest.retry_of_turn_id, Some(failed_turn));

    // 历史：原 user item 只出现一次；新 turn 不写 user item。
    let stored = harness
        .state
        .stores
        .thread
        .load(thread)
        .await
        .expect("读历史");
    let users: Vec<&Item> = stored
        .items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
        .collect();
    assert_eq!(users.len(), 1, "retry 不能把同一句提问写两遍");
    assert_eq!(users[0].turn_id, failed_turn);
    assert!(
        !stored.items.iter().any(
            |item| item.turn_id == turn_id && matches!(item.kind, ItemKind::UserMessage { .. })
        ),
        "retry turn 不应有 user item"
    );
    // 新 turn 的助手回复进历史。
    assert!(stored.items.iter().any(|item| item.turn_id == turn_id
        && matches!(&item.kind, ItemKind::AgentMessage { text } if text == "重试完成")));
}

// ---------------------------------------------------------------- 409 语义

#[tokio::test]
async fn retry_rejects_a_stale_run_id() {
    let harness = Harness::new("stale", Arc::new(TextModel));
    let owner = user_id(OWNER);
    let (thread, old_run, _) = seed_turn(&harness.state, &owner, TurnStatus::Failed, true).await;
    // 后面又跑了一次（成功）：旧 run_id 已经是过期点击。
    let new_run = RunId::now();
    let new_turn = TurnId::now();
    harness
        .state
        .stores
        .thread
        .begin_run(thread, new_run)
        .await
        .expect("第二次 run");
    harness
        .state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnStarted(Turn {
                id: new_turn,
                thread_id: thread,
                run_id: new_run,
                index: 2,
                status: TurnStatus::Running,
            }),
        )
        .await
        .unwrap();
    harness
        .state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnFinished {
                run_id: new_run,
                turn_id: new_turn,
                status: TurnStatus::Completed,
                usage: None,
            },
        )
        .await
        .unwrap();

    let (status, _, body) = harness
        .post_retry(OWNER, thread, json!({ "run_id": old_run.to_string() }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], json!("retry_stale"));
    assert_eq!(body["detail"]["latest_run_id"], json!(new_run.to_string()));
}

#[tokio::test]
async fn retry_rejects_a_run_that_did_not_fail() {
    let harness = Harness::new("not-failed", Arc::new(TextModel));
    let owner = user_id(OWNER);
    let (thread, _, _) = seed_turn(&harness.state, &owner, TurnStatus::Completed, true).await;

    let (status, _, body) = harness.post_retry(OWNER, thread, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], json!("retry_not_failed"));
    assert_eq!(body["detail"]["status"], json!("completed"));
}

#[tokio::test]
async fn retry_requires_a_run_turn_and_a_replayable_prompt() {
    let harness = Harness::new("empty", Arc::new(TextModel));
    let owner = user_id(OWNER);

    // 1) 一条 run 都没有。
    let thread = ThreadId::now();
    harness
        .state
        .stores
        .thread
        .create(thread_row(thread), &owner)
        .await
        .unwrap();
    let (status, _, body) = harness.post_retry(OWNER, thread, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"]["code"], json!("retry_no_run"));

    // 2) 失败在 TurnStarted 之前：没有 turn 可重跑。
    let thread = ThreadId::now();
    harness
        .state
        .stores
        .thread
        .create(thread_row(thread), &owner)
        .await
        .unwrap();
    let run = RunId::now();
    harness
        .state
        .stores
        .thread
        .begin_run(thread, run)
        .await
        .unwrap();
    harness
        .state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnFinished {
                run_id: run,
                turn_id: TurnId::now(),
                status: TurnStatus::Failed,
                usage: None,
            },
        )
        .await
        .unwrap();
    let (status, _, body) = harness.post_retry(OWNER, thread, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"]["code"], json!("retry_no_turn"));

    // 3) 有 turn 但没有 user item（审批续跑那种）：无历史可回放。
    let (thread, _, _) = seed_turn(&harness.state, &owner, TurnStatus::Failed, false).await;
    let (status, _, body) = harness.post_retry(OWNER, thread, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"]["code"], json!("retry_no_prompt"));
}

#[tokio::test]
async fn retry_rejects_a_busy_thread() {
    let harness = Harness::new("busy", Arc::new(TextModel));
    let owner = user_id(OWNER);
    let (thread, _, _) = seed_turn(&harness.state, &owner, TurnStatus::Failed, true).await;
    harness
        .state
        .stores
        .thread
        .begin_run(thread, RunId::now())
        .await
        .expect("再占住线程");

    let (status, _, body) = harness.post_retry(OWNER, thread, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], json!("turn_in_progress"));
}

/// 一条重试链可以继续被重试：retry turn 没有 user item，但 `retry_of_turn_id`
/// 让 `retry_no_prompt` 放行（ADR 0023）。
#[tokio::test]
async fn retry_of_a_retry_turn_is_allowed() {
    let harness = Harness::new("chain", Arc::new(TextModel));
    let owner = user_id(OWNER);
    let (thread, _, turn1) = seed_turn(&harness.state, &owner, TurnStatus::Failed, true).await;

    // 第一次 retry 也失败了（turn2 没有 user item，因为 retry 不复制提问）。
    let run2 = RunId::now();
    let turn2 = TurnId::now();
    harness
        .state
        .stores
        .thread
        .begin_retry_run(thread, run2, turn1)
        .await
        .expect("第一次 retry");
    harness
        .state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnStarted(Turn {
                id: turn2,
                thread_id: thread,
                run_id: run2,
                index: 2,
                status: TurnStatus::Running,
            }),
        )
        .await
        .unwrap();
    harness
        .state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnFinished {
                run_id: run2,
                turn_id: turn2,
                status: TurnStatus::Failed,
                usage: None,
            },
        )
        .await
        .unwrap();
    assert!(
        harness
            .state
            .stores
            .thread
            .turn_prompt(thread, turn2)
            .await
            .unwrap()
            .is_none(),
        "retry turn 不应有 user item"
    );

    let (status, _, body) = harness.post_retry(OWNER, thread, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["retry_of"], json!(turn2.to_string()));
}

// ---------------------------------------------------------------- 边界

#[tokio::test]
async fn retry_is_scoped_to_the_thread_owner() {
    let harness = Harness::new("owner", Arc::new(TextModel));
    let (thread, run, _) =
        seed_turn(&harness.state, &user_id(OWNER), TurnStatus::Failed, true).await;

    let (status, _, body) = harness
        .post_retry(OTHER, thread, json!({ "run_id": run.to_string() }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], json!("thread_not_found"));
}

#[tokio::test]
async fn invalid_run_id_is_400() {
    let harness = Harness::new("bad-id", Arc::new(TextModel));
    let (thread, _, _) = seed_turn(&harness.state, &user_id(OWNER), TurnStatus::Failed, true).await;

    let (status, _, body) = harness
        .post_retry(OWNER, thread, json!({ "run_id": "not-a-uuid" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// 新路由必须进 `--dump-routes`（与 `contract/implemented-routes.json` 同源），
/// 否则 contract job 的 diff 会红。
#[test]
fn retry_route_is_in_the_contract_dump() {
    let declared: Vec<String> = roostbot_api::routes::all_routes()
        .map(|route| format!("{} {}", route.method, route.path))
        .collect();
    assert!(
        declared
            .iter()
            .any(|entry| entry == "POST /api/v1/threads/{thread_id}/retry"),
        "retry 路由必须在路由表里：{declared:?}"
    );
}

// ---------------------------------------------------------------- SSE 帧

#[tokio::test]
async fn retryable_failure_emits_retry_frame_before_turn_completed() {
    let harness = Harness::new("frames", Arc::new(FailingModel));

    // 起一个会失败的回合。线程不存在时消息端点自己建（用我们给的 id）。
    let thread = ThreadId::now();
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/threads/{thread}/messages"))
                .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "message": "写报告" }).to_string()))
                .expect("构造请求"),
        )
        .await
        .expect("路由不应 panic");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let location = response
        .headers()
        .get(header::CONTENT_LOCATION)
        .expect("必须有 Content-Location")
        .to_str()
        .unwrap()
        .to_owned();
    let run_id = location.rsplit('/').next().expect("run_id").to_owned();

    // 订阅该 run 的流，读到 turn_completed 自然结束。
    let stream = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/threads/{thread}/events?run_id={run_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
                .body(Body::empty())
                .expect("构造请求"),
        )
        .await
        .expect("路由不应 panic");
    assert_eq!(stream.status(), StatusCode::OK);
    let text = String::from_utf8_lossy(
        &stream
            .into_body()
            .collect()
            .await
            .expect("读 SSE")
            .to_bytes(),
    )
    .to_string();

    assert!(text.contains("event: retry"), "缺少 retry 帧: {text}");
    assert!(
        text.contains(r#""recovery":"retry""#),
        "retry 帧缺 recovery"
    );
    assert!(
        text.contains(r#""auto_retry":true"#),
        "retry 帧缺 auto_retry"
    );
    assert!(
        text.contains(r#""max_retries":3"#),
        "retry 帧缺 max_retries"
    );
    // retry 必须在 turn_completed 之前。
    let retry_at = text.find("event: retry").expect("有 retry");
    let completed_at = text
        .find("event: turn_completed")
        .expect("有 turn_completed");
    assert!(retry_at < completed_at, "retry 必须在 turn_completed 之前");
    // turn_completed 带 recovery（帧是扁平的 JSON）。
    let completed = &text[completed_at..];
    assert!(
        completed.contains(r#""recovery":"retry""#),
        "turn_completed 缺 recovery: {completed}"
    );
}

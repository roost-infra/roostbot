//! issue #203：线程流 / watch / offload / summarize + 行情聚合 WS 的契约。
//!
//! 覆盖：
//! - `GET /threads/{id}/messages/stream` 与 `/stream` 复用 `/events` 的帧与
//!   `run:<id>#<seq>` 游标（含 `last_event_id` / `contract=v2&cursors=`）；
//! - `GET /threads/{id}/watch` 是 SSE：首帧 `watch_snapshot`，新 run 发
//!   `workflow_started`；
//! - `POST /threads/{id}/summarize` / `offload` 幂等、只在一次批量写入里追加
//!   Summary + Compaction；线程在跑时 409 且不写历史；
//! - `POST /threads/messages` 是旧发送入口的别名；
//! - `/ws/v1/market-data/aggregates/{market}` 与 `/{market}` 走同一条流；
//! - 新路由都进 `--dump-routes`。
//!
//! 全部离网：内存存储 + 内存帧总线，不连数据库 / Redis / 上游。

use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use roostbot_api::{AppState, ModelCatalog};
use roostbot_core::{Env, ItemId, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{Item, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Frame, Notification, Thread, Turn, TurnStatus};
use roostbot_store::ThreadEvent;
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER: &str = "Bearer test-token";
/// `auth::principal_of("test-token")` 的派生结果。
const OWNER_ID: &str = "user-test-token";

fn settings(tag: &str) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: true,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join(format!("roostbot-203-{tag}-{}", ThreadId::now())),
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
    fn new(tag: &str) -> Self {
        let state = AppState::builder(settings(tag), None)
            .with_catalog(std::sync::Arc::new(ModelCatalog::dev_echo()))
            .build();
        Self {
            app: roostbot_api::router(state.clone()),
            state,
        }
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, OWNER)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .expect("构造请求");
        let response = self
            .app
            .clone()
            .oneshot(request)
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
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, headers, value)
    }
}

fn thread_row(id: ThreadId) -> Thread {
    Thread {
        id,
        workspace_id: WorkspaceId::default(),
        title: Some("issue 203".to_owned()),
        parent_thread_id: None,
        bot_id: None,
        settings: ThreadSettings::default(),
        updated_at: String::new(),
    }
}

async fn create_thread(state: &AppState, thread: ThreadId) {
    state
        .stores
        .thread
        .create(thread_row(thread), OWNER_ID)
        .await
        .expect("建线程");
}

/// 种一个已完成回合。`tool` = 额外带一对工具调用 / 结果（offload 计数用）。
async fn seed_turn(
    state: &AppState,
    thread: ThreadId,
    index: u32,
    prompt: &str,
    reply: &str,
    tool: bool,
) {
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
                index,
                status: TurnStatus::Running,
            }),
        )
        .await
        .expect("写 turn");

    let mut items = vec![item(
        turn,
        ItemKind::UserMessage {
            text: prompt.to_owned(),
            images: Vec::new(),
        },
    )];
    if tool {
        items.push(item(
            turn,
            ItemKind::ToolCall {
                call_id: format!("call-{index}"),
                name: "read_file".to_owned(),
                args: json!({ "path": "notes.md" }),
            },
        ));
        items.push(item(
            turn,
            ItemKind::ToolResult {
                call_id: format!("call-{index}"),
                ok: true,
                preview: "file body".to_owned(),
                artifact: None,
            },
        ));
    }
    items.push(item(
        turn,
        ItemKind::AgentMessage {
            text: reply.to_owned(),
        },
    ));
    state
        .stores
        .thread
        .append(thread, ThreadEvent::ItemsUpserted { run_id: run, items })
        .await
        .expect("写 items");
    state
        .stores
        .thread
        .append(
            thread,
            ThreadEvent::TurnFinished {
                run_id: run,
                turn_id: turn,
                status: TurnStatus::Completed,
                usage: None,
            },
        )
        .await
        .expect("收口");
}

fn item(turn_id: TurnId, kind: ItemKind) -> Item {
    Item {
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        seq: None,
        kind,
    }
}

// ---------------------------------------------------------------- 路由清单

#[test]
fn issue_203_routes_are_in_the_contract_dump() {
    let declared: Vec<String> = roostbot_api::routes::all_routes()
        .map(|route| format!("{} {}", route.method, route.path))
        .collect();
    for expected in [
        "POST /api/v1/threads/messages",
        "GET /api/v1/threads/{thread_id}/messages/stream",
        "GET /api/v1/threads/{thread_id}/stream",
        "GET /api/v1/threads/{thread_id}/watch",
        "POST /api/v1/threads/{thread_id}/summarize",
        "POST /api/v1/threads/{thread_id}/offload",
        "GET /ws/v1/market-data/aggregates/{market}",
    ] {
        assert!(
            declared.iter().any(|entry| entry == expected),
            "路由必须是单一路由表的成员：{expected}；实际 {declared:?}"
        );
    }
}

// ---------------------------------------------------------------- SSE 别名

#[tokio::test]
async fn messages_stream_reuses_events_frames_and_cursor() {
    let harness = Harness::new("messages-stream");
    let thread = ThreadId::now();
    create_thread(&harness.state, thread).await;
    let run = RunId::now();
    harness.state.runs.open(thread, run);
    let turn = TurnId::now();
    harness.state.runs.emit(
        run,
        Frame::new(run, thread, 1, Notification::TurnStarted { turn_id: turn }),
    );
    harness.state.runs.emit(
        run,
        Frame::new(
            run,
            thread,
            2,
            Notification::TurnCompleted {
                turn_id: turn,
                status: TurnStatus::Completed,
                error: None,
                usage: None,
                cache_hit_ratio: None,
                next_turn_queued: false,
                token_totals: None,
                recovery: None,
            },
        ),
    );

    let request = Request::builder()
        .uri(format!(
            "/api/v1/threads/{thread}/messages/stream?run_id={run}&last_event_id=1"
        ))
        .header(header::AUTHORIZATION, OWNER)
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        response
            .headers()
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(
        !text.contains("event: turn_started"),
        "last_event_id=1 要跳过头帧：{text}"
    );
    assert!(
        text.contains("event: turn_completed"),
        "终态帧要照常发出：{text}"
    );
    assert!(
        text.contains(&format!("id: run:{run}#2")),
        "游标必须与 /events 同形：{text}"
    );
}

#[tokio::test]
async fn mux_stream_alias_accepts_contract_v2_cursors() {
    let harness = Harness::new("mux-stream");
    let thread = ThreadId::now();
    create_thread(&harness.state, thread).await;
    let run = RunId::now();
    harness.state.runs.open(thread, run);
    let turn = TurnId::now();
    harness.state.runs.emit(
        run,
        Frame::new(run, thread, 1, Notification::TurnStarted { turn_id: turn }),
    );
    harness.state.runs.emit(
        run,
        Frame::new(
            run,
            thread,
            2,
            Notification::TurnCompleted {
                turn_id: turn,
                status: TurnStatus::Completed,
                error: None,
                usage: None,
                cache_hit_ratio: None,
                next_turn_queued: false,
                token_totals: None,
                recovery: None,
            },
        ),
    );

    // 旧 mux 客户端的 entry id 可能带 `-0` 后缀，只取数字部分。
    let request = Request::builder()
        .uri(format!(
            "/api/v1/threads/{thread}/stream?contract=v2&cursors=run:{run}%231-0"
        ))
        .header(header::AUTHORIZATION, OWNER)
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("event: turn_started"), "{text}");
    assert!(text.contains("event: turn_completed"), "{text}");
}

// ---------------------------------------------------------------- watch

#[tokio::test]
async fn watch_emits_snapshot_then_wakes_on_a_new_run() {
    let harness = Harness::new("watch");
    let thread = ThreadId::now();
    create_thread(&harness.state, thread).await;

    let request = Request::builder()
        .uri(format!("/api/v1/threads/{thread}/watch"))
        .header(header::AUTHORIZATION, OWNER)
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let mut body = response.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), body.next())
        .await
        .expect("watch 首帧必须及时到达")
        .expect("流未结束")
        .expect("读首帧");
    let first = String::from_utf8_lossy(&first);
    assert!(first.contains("event: watch_snapshot"), "{first}");
    assert!(first.contains("\"pending_report_back\":false"), "{first}");
    assert!(first.contains(&thread.to_string()), "{first}");

    // 线程出现新的 running run → workflow_started（1s 轮询内）。
    let run = RunId::now();
    harness
        .state
        .stores
        .thread
        .begin_run(thread, run)
        .await
        .expect("起 run");
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !seen.contains("event: workflow_started") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watch 未发出唤醒：{seen}"
        );
        let chunk = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .expect("watch 不应静默")
            .expect("流未结束")
            .expect("读帧");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(seen.contains(&run.to_string()), "唤醒必须带 run_id：{seen}");
    drop(body);
}

// ---------------------------------------------------------------- 压缩

#[tokio::test]
async fn summarize_is_idempotent_and_does_not_destroy_history() {
    let harness = Harness::new("summarize");
    let thread = ThreadId::now();
    create_thread(&harness.state, thread).await;
    seed_turn(&harness.state, thread, 1, "第一轮问题", "第一轮回答", false).await;
    seed_turn(&harness.state, thread, 2, "第二轮问题", "第二轮回答", false).await;
    let before = harness
        .state
        .stores
        .thread
        .load(thread)
        .await
        .unwrap()
        .items
        .len();

    let (status, _, body) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/summarize"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["noop"], false);
    assert_eq!(body["thread_id"], thread.to_string());
    let summary_text = body["summary_text"].as_str().expect("summary_text");
    assert!(
        summary_text.contains("第一轮问题"),
        "摘要要覆盖更早的对话：{summary_text}"
    );
    assert!(body["original_message_count"].as_u64().unwrap() >= 2);
    assert!(body["summary_item_id"].is_string());

    let stored = harness.state.stores.thread.load(thread).await.unwrap();
    let after = stored.items.len();
    assert_eq!(after, before + 2, "只追加 Summary + Compaction 两条");
    assert!(
        stored
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Summary { .. })),
        "历史里必须有摘要边界"
    );
    assert!(
        stored.items.iter().any(|item| matches!(
            &item.kind,
            ItemKind::Compaction { strategy, .. } if strategy == "summary"
        )),
        "历史里必须有压缩账本"
    );

    // 幂等：没有新对话时原样返回，不再追加历史。
    let (status, _, again) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/summarize"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["noop"], true);
    assert_eq!(again["summary_text"], body["summary_text"]);
    assert_eq!(
        harness
            .state
            .stores
            .thread
            .load(thread)
            .await
            .unwrap()
            .items
            .len(),
        after,
        "重复调用不能追加 item"
    );

    // 原始历史仍在（item 只追加、不删除）。
    assert!(stored.items.iter().any(
        |item| matches!(&item.kind, ItemKind::UserMessage { text, .. } if text == "第一轮问题")
    ));
}

#[tokio::test]
async fn offload_reports_tool_counts_and_is_idempotent() {
    let harness = Harness::new("offload");
    let thread = ThreadId::now();
    create_thread(&harness.state, thread).await;
    seed_turn(&harness.state, thread, 1, "旧问题", "旧回答", true).await;
    seed_turn(&harness.state, thread, 2, "新问题", "新回答", false).await;

    let (status, _, body) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/offload"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["offloaded_args"], 1);
    assert_eq!(body["offloaded_reads"], 1);
    assert_eq!(body["next_summary"], Value::Null);

    let items = harness
        .state
        .stores
        .thread
        .load(thread)
        .await
        .unwrap()
        .items
        .len();
    let (status, _, again) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/offload"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["noop"], true);
    assert_eq!(again["offloaded_args"], 1);
    assert_eq!(
        harness
            .state
            .stores
            .thread
            .load(thread)
            .await
            .unwrap()
            .items
            .len(),
        items
    );
}

#[tokio::test]
async fn compaction_is_rejected_while_the_thread_is_running() {
    let harness = Harness::new("busy");
    let thread = ThreadId::now();
    create_thread(&harness.state, thread).await;
    let run = RunId::now();
    harness
        .state
        .stores
        .thread
        .begin_run(thread, run)
        .await
        .expect("线程在跑");
    let before = harness
        .state
        .stores
        .thread
        .load(thread)
        .await
        .unwrap()
        .items
        .len();

    let (status, _, body) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/summarize"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "compaction_in_progress");
    assert_eq!(
        harness
            .state
            .stores
            .thread
            .load(thread)
            .await
            .unwrap()
            .items
            .len(),
        before,
        "409 不能留下任何写入"
    );
}

// ---------------------------------------------------------------- 旧发送入口

#[tokio::test]
async fn legacy_threads_messages_alias_starts_the_target_thread() {
    let harness = Harness::new("legacy-send");
    let thread = ThreadId::now();
    let (status, headers, body) = harness
        .send(
            Method::POST,
            "/api/v1/threads/messages",
            Some(json!({ "thread_id": thread.to_string(), "message": "你好" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(
        headers
            .get(header::CONTENT_LOCATION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("/api/v1/runs/")),
        "旧入口也要回 Content-Location"
    );

    // 缺 thread_id 是 400，而不是落到 `/threads/{id}/messages` 的 405/404。
    let (status, _, body) = harness
        .send(
            Method::POST,
            "/api/v1/threads/messages",
            Some(json!({ "message": "没有线程" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "thread_id_required");
}

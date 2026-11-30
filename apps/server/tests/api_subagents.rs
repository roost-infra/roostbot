//! 批次 6c 的契约测试：子代理的写面（`PUT` 取消 / `DELETE` 移除）。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储。spawner 的运行行为
//! （并发 / 深度 / 完成通知）在 `roostbot-api` 的单测里覆盖；这里只锁定 HTTP 形状：
//! 状态码、`{name}` 的两种解析（短名字 / 线程 id）、归属 404、幂等 `finished`。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use roostbot_agent::message::ToolCall;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, ScriptedModel};
use roostbot_agent::subagent::{ParentScope, SubAgentSpawner, SubAgentSpec};
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::subagent_spawner::{RealSubAgentSpawner, SubAgentLimits};
use roostbot_api::{AppState, ModelCatalog};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{ItemKind, ThreadSettings};
use roostbot_protocol::{Frame, Notification, Thread};
use roostbot_store::{NewSubAgent, SubAgentStatus};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "alice-subagents";
const BOB: &str = "bob-subagents";

const TEST_CATALOG: &str = r#"
{
  "default": "echo",
  "providers": {"local": {"base_url": "", "api_key_env": "UNUSED"}},
  "models": [
    {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}
"#;

static NEXT_IP: AtomicU32 = AtomicU32::new(1);

fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join("roostbot-api-subagents"),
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
    fn new() -> Self {
        Self::with_model(Arc::new(roostbot_api::demo_model::EchoModel))
    }

    fn with_model(model: Arc<dyn Model>) -> Self {
        // 进程级限流按 IP 记账：每个 Harness 一个独立 IP，互不干扰。
        let _ip = format!("10.8.0.{}", NEXT_IP.fetch_add(1, Ordering::Relaxed));
        let catalog = Arc::new(ModelCatalog::from_json(TEST_CATALOG).expect("测试目录合法"));
        let state = AppState::builder(settings(), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .with_artifact_blobs(Arc::new(roostbot_api::artifacts::FakeBlobs::new()))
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
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = if let Some(body) = body {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let response: Response = self
            .app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
            .await
            .expect("路由不应 panic");
        let status = response.status();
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
        (status, body)
    }

    async fn seed_thread(&self, owner: &str, parent: Option<ThreadId>) -> ThreadId {
        let id = ThreadId::now();
        self.state
            .stores
            .thread
            .create(
                Thread {
                    id,
                    workspace_id: WorkspaceId::now(),
                    title: Some("子代理".to_owned()),
                    parent_thread_id: parent,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                owner,
            )
            .await
            .expect("种线程");
        id
    }

    /// 种一个子代理：线程 + 登记行；`status` 为 `None` 表示保持 running。
    async fn seed_subagent(
        &self,
        owner: &str,
        parent: ThreadId,
        status: Option<SubAgentStatus>,
    ) -> (ThreadId, String) {
        let thread = self.seed_thread(owner, Some(parent)).await;
        let name = roostbot_agent::SubAgentHub::next_id();
        self.state
            .stores
            .subagent
            .register(
                NewSubAgent {
                    name: &name,
                    thread_id: thread,
                    parent_thread_id: parent,
                    user_id: owner,
                    parent_turn_id: TurnId::now(),
                    depth: 1,
                    role: Some("research"),
                    run_id: RunId::now(),
                    turn_id: TurnId::now(),
                },
                3,
            )
            .await
            .expect("登记子代理");
        if let Some(status) = status {
            self.state
                .stores
                .subagent
                .finish(&name, status, Some("结论"))
                .await
                .expect("写终态");
        }
        (thread, name)
    }
}

#[tokio::test]
async fn put_on_a_finished_subagent_is_idempotent() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let (thread, _name) = harness
        .seed_subagent(&owner, parent, Some(SubAgentStatus::Completed))
        .await;

    // 两种 name 都可用：线程 id（批次 9a 形状）与短名字。
    let (status, body) = harness
        .send(
            Method::PUT,
            &format!("/api/v1/subagents/{thread}"),
            ALICE,
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!("finished"));
    assert_eq!(body["thread_id"], json!(thread.to_string()));
}

#[tokio::test]
async fn put_resolves_the_short_subagent_name() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let (thread, name) = harness
        .seed_subagent(&owner, parent, Some(SubAgentStatus::Completed))
        .await;

    let (status, body) = harness
        .send(
            Method::PUT,
            &format!("/api/v1/subagents/{name}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!("finished"));
    assert_eq!(body["name"], json!(name));
    assert_eq!(body["thread_id"], json!(thread.to_string()));
}

#[tokio::test]
async fn delete_detaches_without_deleting_the_child_thread() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let (thread, name) = harness
        .seed_subagent(&owner, parent, Some(SubAgentStatus::Completed))
        .await;

    let (status, body) = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/subagents/{name}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);

    // 不再出现在父线程的子代理列表里。
    let (status, body) = harness
        .send(
            Method::GET,
            &format!("/api/v1/subagents?parent_thread_id={parent}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["subagents"], json!([]));

    // 登记行删了，线程本身还在（历史是事实）。
    assert!(
        harness
            .state
            .stores
            .subagent
            .get(&name)
            .await
            .unwrap()
            .is_none()
    );
    let (status, _) = harness
        .send(
            Method::GET,
            &format!("/api/v1/threads/{thread}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn cross_user_put_and_delete_are_404() {
    let harness = Harness::new();
    let alice = user_id(ALICE);
    let parent = harness.seed_thread(&alice, None).await;
    let (thread, name) = harness
        .seed_subagent(&alice, parent, Some(SubAgentStatus::Completed))
        .await;

    for method in [Method::PUT, Method::DELETE] {
        for target in [thread.to_string(), name.clone()] {
            let (status, body) = harness
                .send(
                    method.clone(),
                    &format!("/api/v1/subagents/{target}"),
                    BOB,
                    None,
                )
                .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} {target} 应 404（不泄露存在性）"
            );
            assert_eq!(body["detail"]["code"], json!("subagent_not_found"));
        }
    }
}

#[tokio::test]
async fn unknown_or_non_subagent_names_are_404() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let root = harness.seed_thread(&owner, None).await;

    // 不存在的短名字。
    let (status, _) = harness
        .send(Method::PUT, "/api/v1/subagents/sa-deadbeef", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 根线程不是子代理。
    let (status, _) = harness
        .send(
            Method::PUT,
            &format!("/api/v1/subagents/{root}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 未登记的线程 id 也不区分"格式错"与"不存在"。
    let (status, _) = harness
        .send(Method::DELETE, "/api/v1/subagents/not-a-uuid", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_on_a_running_subagent_without_a_local_flag_is_409() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let (thread, _name) = harness.seed_subagent(&owner, parent, None).await;
    // 让它"在跑"：有 running run，但没有本进程的取消 flag（模拟别的副本）。
    harness
        .state
        .stores
        .thread
        .begin_run(thread, RunId::now())
        .await
        .unwrap();

    let (status, body) = harness
        .send(
            Method::PUT,
            &format!("/api/v1/subagents/{thread}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"]["code"], json!("subagent_busy"));
}

/// 记录每次模型请求里广告了哪些工具（验证批次 6c 的工具面接线）。
#[derive(Debug)]
struct RecordingModel {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl Model for RecordingModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.seen
            .lock()
            .expect("记录锁未被毒化")
            .push(request.tools.iter().map(|tool| tool.name.clone()).collect());
        Ok(ModelResponse {
            text: Some("好的".to_owned()),
            ..ModelResponse::default()
        })
    }
}

#[tokio::test]
async fn turns_advertise_the_subagent_tools() {
    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let harness = Harness::with_model(Arc::new(RecordingModel { seen: seen.clone() }));
    let owner = user_id(ALICE);
    let thread = harness.seed_thread(&owner, None).await;

    let (status, _) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/messages"),
            ALICE,
            Some(json!({ "message": "你好" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // 等后台回合真的跑完（模型被调用一次）。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while seen.lock().expect("记录锁未被毒化").is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "模型未被调用");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let tools = seen.lock().expect("记录锁未被毒化")[0].clone();
    // issue #190 加了三个能力：update（改契约）/ resume（断点续跑）/ 读结构化报告。
    for name in [
        "spawn_agent",
        "send_message",
        "update_agent",
        "resume_agent",
        "wait_agent",
        "read_agent_report",
        "close_agent",
    ] {
        assert!(
            tools.iter().any(|tool| tool == name),
            "缺少工具 {name}: {tools:?}"
        );
    }
}

/// 慢模型 + 一个工具调用：让子回合停在取消检查点上（纯文本完成不经过检查）。
#[derive(Debug, Default)]
struct SlowModel;

#[async_trait]
impl Model for SlowModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        Ok(ModelResponse {
            text: Some("慢慢来".to_owned()),
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "update_plan".to_owned(),
                args: json!({ "plan": [] }),
            }],
            ..ModelResponse::default()
        })
    }
}

#[tokio::test]
async fn put_cancels_a_running_spawned_subagent() {
    let harness = Harness::with_model(Arc::new(SlowModel));
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    harness
        .state
        .stores
        .thread
        .begin_run(parent, roostbot_core::RunId::now())
        .await
        .unwrap();

    let spawner = RealSubAgentSpawner::new(harness.state.clone(), SubAgentLimits::default());
    let handle = spawner
        .spawn(
            ParentScope {
                thread_id: parent,
                turn_id: TurnId::now(),
            },
            SubAgentSpec::new("慢任务"),
        )
        .await
        .expect("spawn 应成功");
    let record = harness
        .state
        .stores
        .subagent
        .by_thread(handle.thread_id)
        .await
        .unwrap()
        .expect("登记行应存在");

    let (status, body) = harness
        .send(
            Method::PUT,
            &format!("/api/v1/subagents/{}", handle.thread_id),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!("cancelled"));

    // 引擎在检查点退出后，回合终态变 cancelled。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let run = harness
            .state
            .stores
            .thread
            .run_for_turn(handle.thread_id, record.turn_id)
            .await
            .unwrap();
        if run.is_some_and(|run| run.status == roostbot_protocol::TurnStatus::Cancelled) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "回合未变成 cancelled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// issue #306：父回合的 SSE 上能看到子代理的实时卡片帧。
///
/// 刻意**先连 SSE、再 spawn**：`subagent_started` 等帧必须走父 run 的实时通道，
/// 而不是靠回放补出来（否则测不到 spawner 的转发路径）。
#[tokio::test]
async fn parent_sse_receives_the_subagent_frames() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let parent_run = RunId::now();
    harness
        .state
        .stores
        .thread
        .begin_run(parent, parent_run)
        .await
        .expect("父回合占住线程");
    harness.state.runs.open(parent, parent_run);

    // 1) 先建立父回合的 SSE 连接（`GET /threads/{id}/events`）。
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!(
            "/api/v1/threads/{parent}/events?run_id={parent_run}"
        ))
        .header(header::AUTHORIZATION, format!("Bearer {ALICE}"))
        .body(Body::empty())
        .expect("构造 SSE 请求");
    let response = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("路由不应 panic");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let mut body = response.into_body().into_data_stream();

    // 2) 连接建立之后再起子代理：帧只能来自实时转发。
    let spawner = RealSubAgentSpawner::new(harness.state.clone(), SubAgentLimits::default());
    let handle = spawner
        .spawn(
            ParentScope {
                thread_id: parent,
                turn_id: TurnId::now(),
            },
            SubAgentSpec::new("找调用点"),
        )
        .await
        .expect("spawn 应成功");

    // 3) 读 SSE 直到子代理收口（父回合本身不在跑，这条流不会自己结束）。
    let mut decoder = roostbot_protocol::sse::FrameDecoder::new();
    let mut frames: Vec<Frame> = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !frames
        .iter()
        .any(|frame| matches!(frame.notification, Notification::SubAgentDone { .. }))
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等父 SSE 的子代理帧超时: {frames:?}");
        let chunk = tokio::time::timeout(remaining, body.next())
            .await
            .expect("等 SSE 数据超时")
            .expect("SSE 流提前结束");
        let chunk = chunk.expect("读 SSE 数据块");
        frames.extend(decoder.push(&String::from_utf8_lossy(&chunk)));
    }

    // 契约形状：started 在最前；agent / parent_run_id 都**扁平**在帧顶层。
    assert_eq!(
        frames[0].notification.type_name(),
        "subagent_started",
        "父 SSE 首帧必须是 subagent_started: {:?}",
        frames[0]
    );
    let started = frames.iter().find_map(|frame| match &frame.notification {
        Notification::SubAgentStarted {
            agent,
            parent_run_id,
            child_thread_id,
            ..
        } => Some((agent.clone(), *parent_run_id, *child_thread_id)),
        _ => None,
    });
    let (agent, started_parent_run, child_thread) =
        started.expect("父 SSE 必须收到 subagent_started");
    assert_eq!(agent, format!("task:{}", handle.id));
    assert_eq!(started_parent_run, parent_run);
    assert_eq!(child_thread, handle.thread_id);
    // 转发帧的传输定位也在父 run / 父线程上。
    for frame in &frames {
        assert_eq!(frame.run_id, parent_run);
        assert_eq!(frame.thread_id, parent);
    }
    assert!(
        matches!(
            frames.last().map(|frame| &frame.notification),
            Some(Notification::SubAgentDone { .. })
        ),
        "终帧必须是 subagent_done: {:?}",
        frames.last()
    );
}

/// issue #306（刷新恢复）：`spawn_agent` 的 `tool_result` item 必须带
/// `artifact.task_id`，前端刷新后靠它与 `task:sa-xxx` 卡片重新对上。
///
/// 内存模式（无数据库）下 `spawn_run` 装配的是 `FakeSubAgentSpawner`，
/// 但它返回的 `agent_id` 与线上形状一致：`preview` 里就是同一个 id。
#[tokio::test]
async fn spawn_agent_tool_result_carries_the_task_id_artifact() {
    let model = ScriptedModel::new(vec![
        ModelResponse {
            text: Some("先派一个".to_owned()),
            tool_calls: vec![ToolCall {
                id: "call-spawn".to_owned(),
                name: "spawn_agent".to_owned(),
                args: json!({ "message": "查调用点" }),
            }],
            ..ModelResponse::default()
        },
        ModelResponse {
            text: Some("已安排".to_owned()),
            ..ModelResponse::default()
        },
    ]);
    let harness = Harness::with_model(Arc::new(model));
    let owner = user_id(ALICE);
    let thread = harness.seed_thread(&owner, None).await;
    let (status, _) = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{thread}/messages"),
            ALICE,
            Some(json!({ "message": "派个子代理" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let item = loop {
        let stored = harness
            .state
            .stores
            .thread
            .load(thread)
            .await
            .expect("读线程历史");
        if let Some(item) = stored
            .items
            .iter()
            .find(|item| matches!(&item.kind, ItemKind::ToolResult { call_id, .. } if call_id == "call-spawn"))
        {
            break item.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "spawn_agent 的 tool_result 未落库"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };

    let ItemKind::ToolResult {
        preview, artifact, ..
    } = &item.kind
    else {
        panic!("期望 tool_result，实际: {:?}", item.kind);
    };
    let artifact = artifact
        .as_ref()
        .expect("spawn_agent 的 tool_result 必须带 artifact（刷新后靠它关联卡片）");
    let task_id = artifact["task_id"]
        .as_str()
        .expect("artifact 必须带字符串 task_id");
    assert!(
        task_id.starts_with("sa-"),
        "task_id 是子代理短名字: {task_id}"
    );
    assert_eq!(artifact["action"], "spawned");
    assert!(
        preview.contains(task_id),
        "artifact.task_id 必须是本次派生的那个子代理: {preview} vs {task_id}"
    );
}

/// issue #306（刷新恢复）：list 视图的加性字段 `task_id` 是登记表短名字
/// （`sa-xxxxxxxx`），前端据此把 refresh list 与 live 车道的 `task:sa-xxx` 对齐。
/// `name` 仍是线程 UUID（dsalpha 既有契约），没有登记行的老线程 `task_id` 是 null。
#[tokio::test]
async fn list_subagents_exposes_the_short_task_id() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let (thread, name) = harness
        .seed_subagent(&owner, parent, Some(SubAgentStatus::Completed))
        .await;
    // 批次 9a 的老线程：parent_thread_id 非空，但没有登记行。
    let orphan = harness.seed_thread(&owner, Some(parent)).await;

    let (status, body) = harness
        .send(
            Method::GET,
            &format!("/api/v1/subagents?parent_thread_id={parent}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let views = body["subagents"].as_array().expect("subagents 是数组");
    assert_eq!(views.len(), 2, "两个子线程都应出现在列表里: {body}");

    let registered = views
        .iter()
        .find(|view| view["thread_id"] == json!(thread.to_string()))
        .expect("登记的线程应在列表里");
    // `name` 保持线程 UUID（既有契约，别改）。
    assert_eq!(registered["name"], json!(thread.to_string()));
    assert_eq!(registered["task_id"], json!(name));

    let unregistered = views
        .iter()
        .find(|view| view["thread_id"] == json!(orphan.to_string()))
        .expect("老线程也应在列表里");
    assert_eq!(unregistered["name"], json!(orphan.to_string()));
    assert_eq!(
        unregistered["task_id"],
        Value::Null,
        "没有登记行时 task_id 是 null（不伪造 id）"
    );
}

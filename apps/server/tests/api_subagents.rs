//! issue #315 的契约测试：`/api/v1/subagents` 是 subagent **模版目录**
//! （builtin base + 用户 custom / override），不是 child thread 列表。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储。这里只锁定 HTTP 形状：
//! 状态码、`SubagentView` 字段、version 409、override 的创建/重置/删除。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::{AppState, ModelCatalog};
use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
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

    async fn list(&self, token: &str) -> Value {
        let (status, body) = self
            .send(Method::GET, "/api/v1/subagents", token, None)
            .await;
        assert_eq!(status, StatusCode::OK, "list: {body}");
        body
    }

    fn row<'a>(body: &'a Value, name: &str) -> &'a Value {
        body["subagents"]
            .as_array()
            .expect("subagents 是数组")
            .iter()
            .find(|row| row["name"] == json!(name))
            .unwrap_or_else(|| panic!("列表里没有 {name}: {body}"))
    }

    async fn create_custom(&self, token: &str, name: &str) -> Value {
        let (status, body) = self
            .send(
                Method::PUT,
                &format!("/api/v1/subagents/{name}"),
                token,
                Some(json!({
                    "version": null,
                    "fields": {
                        "description": "只做估值",
                        "instructions": "谨慎、先给假设",
                        "tools": ["web", "market_data"],
                    }
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "create {name}: {body}");
        body
    }
}

/// `GET /subagents` = builtin 目录，不再返回 child threads。
#[tokio::test]
async fn list_returns_the_builtin_catalog_not_child_threads() {
    let harness = Harness::new();
    let owner = user_id(ALICE);
    let parent = harness.seed_thread(&owner, None).await;
    let child = harness.seed_thread(&owner, Some(parent)).await;

    let body = harness.list(ALICE).await;
    let rows = body["subagents"].as_array().expect("subagents 是数组");
    let expected: Vec<&str> = roostbot_api::subagent_roles::all()
        .iter()
        .map(|role| role.name.as_str())
        .collect();
    let names: Vec<&str> = rows.iter().filter_map(|row| row["name"].as_str()).collect();
    assert_eq!(names, expected, "只列 builtin（按目录顺序）: {body}");
    assert!(
        !names.contains(&child.to_string().as_str()),
        "child thread 不能出现在模版页: {body}"
    );
    for row in rows {
        assert_eq!(row["kind"], json!("base"));
        assert_eq!(row["source"], json!("builtin"));
        assert!(row["description"].is_string(), "description 永远不是 null");
        assert!(row["instructions"].is_string());
        assert_eq!(row["edited"], json!(false));
        assert!(row["version"].is_string());
        assert!(row["base"].is_object(), "base 自己的值用于重置");
    }
    assert_eq!(body["limits"]["max_custom"], json!(50));
}

/// 创建 → 列表可见 → 更新；旧 version → 409；删除。刷新（再读列表）仍在/不在。
#[tokio::test]
async fn custom_subagent_round_trip() {
    let harness = Harness::new();
    let created = harness.create_custom(ALICE, "valuation-helper").await;
    assert_eq!(created["name"], json!("valuation-helper"));
    assert_eq!(created["kind"], json!("custom"));
    assert_eq!(created["source"], json!("custom"));
    assert_eq!(created["description"], json!("只做估值"));
    assert_eq!(created["instructions"], json!("谨慎、先给假设"));
    assert_eq!(created["base"], Value::Null);
    let version = created["version"].as_str().expect("version").to_owned();

    let listed = harness.list(ALICE).await;
    assert_eq!(Harness::row(&listed, "valuation-helper"), &created);

    let (status, updated) = harness
        .send(
            Method::PUT,
            "/api/v1/subagents/valuation-helper",
            ALICE,
            Some(json!({
                "version": version,
                "fields": { "description": "只做 A 股估值", "enabled": true }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["description"], json!("只做 A 股估值"));
    assert_eq!(updated["instructions"], json!("谨慎、先给假设"));
    assert_ne!(updated["version"], json!(version));

    // 旧 version 再写 → 409 version_conflict。
    let (status, conflict) = harness
        .send(
            Method::PUT,
            "/api/v1/subagents/valuation-helper",
            ALICE,
            Some(json!({ "version": version, "fields": { "description": "x" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["detail"]["code"], json!("version_conflict"));

    let current = updated["version"].as_str().expect("version");
    let (status, _) = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/subagents/valuation-helper?version={current}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let listed = harness.list(ALICE).await;
    assert!(
        !listed["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == json!("valuation-helper")),
        "删除后刷新不再出现: {listed}"
    );
}

/// 改 builtin 生成 override；DELETE 是重置回 base，而不是删掉 base。
#[tokio::test]
async fn editing_a_builtin_creates_an_override_and_delete_resets_it() {
    let harness = Harness::new();
    let listed = harness.list(ALICE).await;
    let base = Harness::row(&listed, "research");
    assert_eq!(base["kind"], json!("base"));
    assert_eq!(base["edited"], json!(false));
    let base_description = base["description"].clone();
    let base_instructions = base["instructions"].clone();
    let base_version = base["version"].as_str().expect("version").to_owned();

    let (status, edited) = harness
        .send(
            Method::PUT,
            "/api/v1/subagents/research",
            ALICE,
            Some(json!({
                "version": base_version,
                "fields": { "description": "我的研究角色" }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["kind"], json!("base"), "override 仍是 base 行");
    assert_eq!(edited["source"], json!("builtin"));
    assert_eq!(edited["edited"], json!(true));
    assert_eq!(edited["description"], json!("我的研究角色"));
    assert_eq!(
        edited["instructions"], base_instructions,
        "未改的正文仍来自 base"
    );
    assert!(
        edited["user_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field == "description"),
        "{edited}"
    );
    let version = edited["version"].as_str().expect("version").to_owned();

    let (status, _) = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/subagents/research?version={version}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let listed = harness.list(ALICE).await;
    let reset = Harness::row(&listed, "research");
    assert_eq!(reset["edited"], json!(false));
    assert_eq!(reset["description"], base_description, "重置回到 base");
    assert_eq!(reset["instructions"], base_instructions);
}

/// 用户行按 user_id 隔离。
#[tokio::test]
async fn custom_rows_are_per_user() {
    let harness = Harness::new();
    harness.create_custom(ALICE, "alice-only").await;

    let alice = harness.list(ALICE).await;
    Harness::row(&alice, "alice-only");

    let bob = harness.list(BOB).await;
    assert!(
        !bob["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == json!("alice-only")),
        "bob 不该看到 alice 的模版: {bob}"
    );
}

/// 未知字段 → 400 字段错误；保留名 / 非法名字 → 400。
#[tokio::test]
async fn invalid_writes_are_refused_with_field_errors() {
    let harness = Harness::new();

    let (status, body) = harness
        .send(
            Method::PUT,
            "/api/v1/subagents/bad-fields",
            ALICE,
            Some(json!({ "version": null, "fields": { "bogus": true } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["errors"][0]["field"], json!("bogus"));

    for name in ["main", "Not-Lower", "has space"] {
        let (status, body) = harness
            .send(
                Method::PUT,
                &format!("/api/v1/subagents/{}", name.replace(' ', "%20")),
                ALICE,
                Some(json!({ "version": null, "fields": { "description": "x" } })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(body["detail"]["errors"][0]["field"], json!("name"));
    }
}

/// 详情（模版名）返回一个 description 为字符串的 view。
#[tokio::test]
async fn detail_returns_a_view_with_a_string_description() {
    let harness = Harness::new();
    harness.create_custom(ALICE, "detail-check").await;

    let (status, body) = harness
        .send(Method::GET, "/api/v1/subagents/detail-check", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["subagent"]["name"], json!("detail-check"));
    assert_eq!(body["subagent"]["description"], json!("只做估值"));
    assert!(body["subagent"]["description"].is_string());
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

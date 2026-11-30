//! Workflow HTTP 契约测试（issue #180）：全部离网（内存存储）。
//!
//! 覆盖定义 CRUD、乐观并发、归属隔离、run 入队与取消、内置定义可见性。
//! 真实的 DAG 执行在 `roostbot-workflow` 的单测与 worker 路径里。

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
use roostbot_protocol::Thread;
use roostbot_protocol::Workspace;
use roostbot_protocol::workspace::{WorkspaceAccess, WorkspaceStatus};
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER_TOKEN: &str = "owner-token";
const OTHER_TOKEN: &str = "intruder-token";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join("roostbot-workflow-tests"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

struct Harness {
    app: Router,
    state: AppState,
    thread_id: ThreadId,
}

impl Harness {
    async fn new() -> Self {
        let state = AppState::new(test_settings(), None);
        let workspace_id = WorkspaceId::now();
        state
            .stores
            .workspace
            .create(Workspace {
                id: workspace_id,
                owner_id: user_id(OWNER_TOKEN),
                name: "lab".to_owned(),
                description: None,
                access: WorkspaceAccess::WorkspaceWrite,
                status: WorkspaceStatus::Ready,
                computer_id: None,
                dir_name: "lab".to_owned(),
                root_path: "/tmp/lab".to_owned(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .expect("建工作区");
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id,
                    title: Some("workflow".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: roostbot_protocol::ThreadSettings::default(),
                    updated_at: String::new(),
                },
                &user_id(OWNER_TOKEN),
            )
            .await
            .expect("建线程");
        let app = roostbot_api::router(state.clone());
        Self {
            app,
            state,
            thread_id,
        }
    }

    async fn call(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some(body) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&body).unwrap())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, headers, json)
    }
}

fn definition() -> Value {
    json!({
        "description": "测试用",
        "steps": [
            {"id": "seed", "type": "pass", "value": {"ok": true}},
            {"id": "report", "type": "agent", "prompt": "{{steps.seed}}", "depends_on": ["seed"]}
        ]
    })
}

#[tokio::test]
async fn defined_crud_is_owner_scoped_and_versioned() {
    let harness = Harness::new().await;

    // 非法定义 → 400，且不落库。
    let (status, _, body) = harness
        .call(
            Method::PUT,
            "/api/v1/workflows/bad",
            OWNER_TOKEN,
            Some(json!({"definition": {"steps": [
                {"id": "a", "type": "agent", "prompt": " "}
            ]}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "invalid_step");

    // 创建。
    let (status, _, body) = harness
        .call(
            Method::PUT,
            "/api/v1/workflows/demo",
            OWNER_TOKEN,
            Some(json!({"definition": definition()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], 1);
    assert_eq!(body["source"], "user");

    // 列表：用户定义 + 内置 ticker-briefs。
    let (status, _, body) = harness
        .call(Method::GET, "/api/v1/workflows", OWNER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = body["workflows"]
        .as_array()
        .expect("workflows 数组")
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert!(names.contains(&"demo"));
    assert!(names.contains(&"ticker-briefs"));

    // 读单个。
    let (status, _, body) = harness
        .call(Method::GET, "/api/v1/workflows/demo", OWNER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["definition"]["steps"][0]["id"], "seed");

    // 乐观并发：过期 version → 409。
    let (status, _, body) = harness
        .call(
            Method::PUT,
            "/api/v1/workflows/demo",
            OWNER_TOKEN,
            Some(json!({"definition": definition(), "expected_version": 99})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "version_conflict");

    // 归属隔离：别的用户看不到。
    let (status, _, _) = harness
        .call(Method::GET, "/api/v1/workflows/demo", OTHER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 删除 → 204。
    let (status, _, _) = harness
        .call(Method::DELETE, "/api/v1/workflows/demo", OWNER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = harness
        .call(Method::GET, "/api/v1/workflows/demo", OWNER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn run_requires_thread_and_cancel_is_cas() {
    let harness = Harness::new().await;
    harness
        .call(
            Method::PUT,
            "/api/v1/workflows/demo",
            OWNER_TOKEN,
            Some(json!({"definition": definition()})),
        )
        .await;

    // 缺 thread_id → 400。
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/workflows/demo/run",
            OWNER_TOKEN,
            Some(json!({"params": {}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "thread_id_required");

    // 不存在 / 不属于自己的线程 → 404。
    let (status, _, _) = harness
        .call(
            Method::POST,
            "/api/v1/workflows/demo/run",
            OTHER_TOKEN,
            Some(json!({"thread_id": harness.thread_id.to_string()})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 正常入队 → 202 + Content-Location。
    let (status, headers, body) = harness
        .call(
            Method::POST,
            "/api/v1/workflows/demo/run",
            OWNER_TOKEN,
            Some(json!({"thread_id": harness.thread_id.to_string(), "params": {}})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "queued");
    let run_id = body["run_id"].as_str().expect("run_id");
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        format!("/api/v1/workflows/runs/{run_id}")
    );

    // 读账本：queued + 空 steps。
    let (status, _, body) = harness
        .call(
            Method::GET,
            &format!("/api/v1/workflows/runs/{run_id}"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "queued");
    assert_eq!(body["steps"], json!([]));

    // 取消：queued → cancelled；第二次是幂等（cancelled:false）。
    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/workflows/runs/{run_id}/cancel"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "cancelled");
    assert_eq!(body["cancelled"], true);

    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/workflows/runs/{run_id}/cancel"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["cancelled"], false);

    // run 账本在存储里也是 cancelled（不是只有响应层）。
    let run = harness
        .state
        .stores
        .workflow
        .get_run(run_id.parse().unwrap())
        .await
        .unwrap()
        .expect("run 存在");
    assert_eq!(run.status, roostbot_store::WorkflowRunStatus::Cancelled);
}

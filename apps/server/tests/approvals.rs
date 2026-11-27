//! 审批 HTTP 契约测试：全部离网。
//!
//! `AppState::new(..., None)` 落到 `MemoryThreadStore` + `MemoryApprovalStore`，
//! 线程归属靠 `ThreadStore::create(thread, user_id)` 预置，所以 403 可测。

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use chrono::{TimeDelta, Utc};
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_api::AppState;
use roostbot_api::catalog::{FixedModelFactory, ModelCatalog};
use roostbot_core::{Env, ItemId, RunId, Settings, ThreadId, TurnId};
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
use roostbot_store::NewApproval;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const CATALOG: &str = r#"
{
  "default": "echo",
  "providers": {
    "local": {"base_url": "", "api_key_env": "UNUSED"}
  },
  "models": [
    {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}
"#;

/// 作答会起一个**续跑回合**：这里只需要一个永远有话说、且不出网的模型。
#[derive(Debug)]
struct AlwaysText;

#[async_trait::async_trait]
impl Model for AlwaysText {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(ModelResponse {
            text: Some("收到".to_owned()),
            usage: Usage::default(),
            ..ModelResponse::default()
        })
    }
}

const OWNER_TOKEN: &str = "owner-token";
const OTHER_TOKEN: &str = "intruder-token";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        // 每个夹具一个独立 data_dir：作答会起续跑回合，工作区目录不能串。
        data_dir: std::env::temp_dir().join(format!("roostbot-approval-tests-{}", Uuid::now_v7())),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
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
    /// 建一个属于 `OWNER_TOKEN` 的线程。
    async fn new() -> Self {
        // 作答现在会**续跑**（起一个没有 user 消息的新回合），所以夹具必须能
        // 解析出模型：注入固定工厂，默认模型 key 仍然走目录里的 `echo`。
        let state = AppState::builder(test_settings(), None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(AlwaysText))))
            .build();
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: roostbot_core::WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                &user_id(OWNER_TOKEN),
            )
            .await
            .expect("内存线程存储建线程失败");
        let app = roostbot_api::router(state.clone());
        Self {
            app,
            state,
            thread_id,
        }
    }

    /// 直接往存储里种一条待决审批（不再跑引擎，测试只关心 HTTP 面）。
    async fn seed(&self, tool: &str, expires_in_secs: i64) -> Uuid {
        let approval = self
            .state
            .stores
            .approval
            .create_pending(NewApproval {
                id: Uuid::now_v7(),
                thread_id: self.thread_id,
                run_id: RunId::now(),
                turn_id: TurnId::now(),
                item_id: ItemId::now(),
                tool: tool.to_owned(),
                action_kind: roostbot_core::ActionKind::ToolApproval,
                tool_call_id: Some("call_00_seed".to_owned()),
                arguments: json!({"path": "a.txt"}),
                risk: None,
                expires_at: Utc::now() + TimeDelta::seconds(expires_in_secs),
            })
            .await
            .expect("内存审批存储建种子失败");
        approval.id
    }

    async fn call(
        &self,
        method: Method,
        uri: impl Into<String>,
        token: &str,
        body: Option<Value>,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri.into())
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        self.app
            .clone()
            .oneshot(builder.body(body).expect("测试请求可构造"))
            .await
            .expect("路由不应 panic")
    }

    async fn answer(&self, id: Uuid, token: &str, decision: &str) -> Response {
        self.call(
            Method::POST,
            format!("/api/v1/approvals/{id}/answer"),
            token,
            Some(json!({ "decision": decision })),
        )
        .await
    }

    async fn get(&self, id: Uuid, token: &str) -> Response {
        self.call(Method::GET, format!("/api/v1/approvals/{id}"), token, None)
            .await
    }

    async fn list(&self, token: &str) -> Response {
        self.call(
            Method::GET,
            format!("/api/v1/threads/{}/approvals", self.thread_id),
            token,
            None,
        )
        .await
    }

    async fn status_of(&self, id: Uuid) -> roostbot_store::Approval {
        self.state
            .stores
            .approval
            .get(id)
            .await
            .expect("存储可读")
            .expect("审批存在")
    }
}

async fn body_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体可读")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("响应体是 JSON")
}

// ------------------------------------------------------------------- 作答

#[tokio::test]
async fn answer_approve() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", 60).await;

    let response = harness.answer(id, OWNER_TOKEN, "approve").await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "作答 = 结算 + 续跑：202 + Content-Location（与发消息一致）"
    );
    let location = response
        .headers()
        .get(header::CONTENT_LOCATION)
        .expect("必须回 Content-Location")
        .to_str()
        .expect("头是 ASCII")
        .to_owned();
    let json = body_json(response).await;
    assert_eq!(json["status"], "approved");
    assert_eq!(json["decision"], "approve");
    assert_eq!(json["decided_by"], user_id(OWNER_TOKEN));
    assert_eq!(json["tool"], "write_file");
    assert!(json["decided_at"].is_string(), "必须回 decided_at");
    let run_id = json["run_id"].as_str().expect("回续跑的 run_id");
    assert_eq!(location, format!("/api/v1/runs/{run_id}"));
    assert!(json["turn_id"].is_string(), "回续跑的 turn_id");

    // GET 单个读到的是同一份事实。
    let response = harness.get(id, OWNER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["status"], "approved");
    assert_eq!(json["decision"], "approve");
}

#[tokio::test]
async fn answer_deny() {
    let harness = Harness::new().await;
    let id = harness.seed("run_command", 60).await;

    let response = harness.answer(id, OWNER_TOKEN, "deny").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let json = body_json(response).await;
    assert_eq!(json["status"], "denied");
    assert_eq!(json["decision"], "deny");
    assert_eq!(json["decided_by"], user_id(OWNER_TOKEN));
}

#[tokio::test]
async fn answer_always_writes_rule() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", 60).await;

    let response = harness.answer(id, OWNER_TOKEN, "approve_always").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let json = body_json(response).await;
    assert_eq!(json["status"], "approved");
    assert_eq!(json["decision"], "approve_always");

    assert!(
        harness
            .state
            .stores
            .approval
            .has_rule(harness.thread_id, "write_file")
            .await
            .expect("规则表可读"),
        "approve_always 必须写 approval_rules(thread_id, tool)"
    );
    // 作用域是线程：别的工具不受影响。
    assert!(
        !harness
            .state
            .stores
            .approval
            .has_rule(harness.thread_id, "run_command")
            .await
            .expect("规则表可读")
    );
}

#[tokio::test]
async fn double_answer_is_409() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", 60).await;

    let first = harness.answer(id, OWNER_TOKEN, "approve").await;
    assert_eq!(first.status(), StatusCode::ACCEPTED);

    let second = harness.answer(id, OWNER_TOKEN, "deny").await;
    assert_eq!(
        second.status(),
        StatusCode::CONFLICT,
        "重复作答不是 500，是 409"
    );
    let json = body_json(second).await;
    assert_eq!(json["detail"]["code"], "approval_already_decided");
    assert_eq!(json["detail"]["decision"], "approve", "回上一次的结论");
    assert!(json["detail"]["decided_at"].is_string());

    // 第一次的结论没有被覆盖。
    let stored = harness.status_of(id).await;
    assert_eq!(stored.decision.as_deref(), Some("approve"));
}

#[tokio::test]
async fn expired_answer_is_409() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", -5).await;

    let response = harness.answer(id, OWNER_TOKEN, "approve").await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "approval_expired");
    assert!(
        json["detail"]["expired_at"].is_string(),
        "过期要带 expired_at"
    );

    // 作答路径顺手落库：紧接着的 GET 也应是 expired。
    let stored = harness.status_of(id).await;
    assert_eq!(stored.status, roostbot_store::ApprovalStatus::Expired);
    assert_eq!(stored.decision.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn other_users_answer_is_403() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", 60).await;

    let response = harness.answer(id, OTHER_TOKEN, "approve").await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "approval_forbidden");

    assert_eq!(
        harness.status_of(id).await.status,
        roostbot_store::ApprovalStatus::Pending,
        "越权作答不能改动状态"
    );
}

#[tokio::test]
async fn invalid_decision_is_400() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", 60).await;

    let response = harness
        .call(
            Method::POST,
            format!("/api/v1/approvals/{id}/answer"),
            OWNER_TOKEN,
            Some(json!({ "decision": "maybe" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "invalid_decision");

    // 缺字段同样是 400，而不是 422 文本。
    let response = harness
        .call(
            Method::POST,
            format!("/api/v1/approvals/{id}/answer"),
            OWNER_TOKEN,
            Some(json!({})),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        harness.status_of(id).await.status,
        roostbot_store::ApprovalStatus::Pending
    );
}

// ------------------------------------------------------------------- 读取

#[tokio::test]
async fn list_only_pending() {
    let harness = Harness::new().await;
    let pending = harness.seed("write_file", 60).await;
    let decided = harness.seed("run_command", 60).await;
    assert_eq!(
        harness
            .answer(decided, OWNER_TOKEN, "approve")
            .await
            .status(),
        StatusCode::ACCEPTED
    );

    let response = harness.list(OWNER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    let items = json["items"].as_array().expect("items 是数组");
    assert_eq!(items.len(), 1, "默认只回 pending");
    assert_eq!(items[0]["id"], pending.to_string());
    assert_eq!(items[0]["status"], "pending");
    assert_eq!(items[0]["decision"], Value::Null);

    // 显式 `?status=pending` 等价；其余状态明确 400。
    let explicit = harness
        .call(
            Method::GET,
            format!(
                "/api/v1/threads/{}/approvals?status=pending",
                harness.thread_id
            ),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(explicit.status(), StatusCode::OK);

    let invalid = harness
        .call(
            Method::GET,
            format!(
                "/api/v1/threads/{}/approvals?status=approved",
                harness.thread_id
            ),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(invalid).await["detail"]["code"], "invalid_status");
}

#[tokio::test]
async fn unknown_approval_is_404() {
    let harness = Harness::new().await;
    let response = harness.get(Uuid::now_v7(), OWNER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "approval_not_found"
    );
}

#[tokio::test]
async fn other_users_list_is_403() {
    let harness = Harness::new().await;
    harness.seed("write_file", 60).await;

    let response = harness.list(OTHER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "approval_forbidden"
    );
}

#[tokio::test]
async fn other_users_get_is_403() {
    let harness = Harness::new().await;
    let id = harness.seed("write_file", 60).await;

    let response = harness.get(id, OTHER_TOKEN).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "approval_forbidden"
    );
}

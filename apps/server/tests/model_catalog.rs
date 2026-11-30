//! 模型目录接进 HTTP 面：清单过滤、发消息选模型、错误映射。**全部离网**。
//!
//! 假工厂固定返回 `EchoModel`，所以这些测试不依赖任何 provider 密钥或网络。

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError};
use roostbot_api::{Admission, AppState, EchoModel, ModelCatalog, ModelFactory, ResolvedModel};
use roostbot_core::{Env, Settings, ThreadId};
use roostbot_store::MemoryThreadStore;
use serde_json::json;
use tower::ServiceExt;

const THREAD: &str = "018f0000-0000-7000-8000-000000000000";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::path::PathBuf::from("./data"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

/// 假工厂：不碰 provider，直接回声。测试靠它验证"回合真的跑了"。
#[derive(Debug)]
struct EchoFactory;

impl ModelFactory for EchoFactory {
    fn build(&self, _resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        Ok(Arc::new(EchoModel))
    }
}

/// 测试清单：echo 是默认；alpha/beta 可切换；premium 需要 tier 3；
/// locked-hidden 不可见；cloud 指向一个故意不存在的密钥环境变量。
fn catalog_json() -> &'static str {
    r#"
    {
      "default": "echo",
      "models": [
        {"key":"echo","display_name":"Echo (dev)","provider":"local",
         "model_id":"echo","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"alpha","display_name":"Alpha","provider":"local",
         "model_id":"alpha","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"beta","display_name":"Beta","provider":"local",
         "model_id":"beta","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"premium","display_name":"Premium","provider":"local",
         "model_id":"premium","tier":3,"visible":true,
         "context_window":200000,"reasoning_efforts":["low","high"]},
        {"key":"hidden","display_name":"Hidden","provider":"local",
         "model_id":"hidden","tier":0,"visible":false,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"cloud","display_name":"Cloud","provider":"cloud",
         "model_id":"cloud-model","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]}
      ],
      "providers": {
        "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
        "cloud": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_TEST_KEY_DEFINITELY_NOT_SET"}
      }
    }
    "#
}

fn state_with_catalog(json: &str) -> AppState {
    let catalog = ModelCatalog::from_json(json).expect("测试清单是合法 JSON");
    AppState::with_model_factory(
        test_settings(),
        None,
        Admission::with_limit(4),
        Arc::new(MemoryThreadStore::new()),
        Arc::new(catalog),
        Arc::new(EchoFactory),
    )
}

fn app_with_catalog(json: &str) -> axum::Router {
    roostbot_api::router(state_with_catalog(json))
}

fn thread_id() -> ThreadId {
    THREAD.parse().expect("THREAD 是合法 UUID")
}

async fn post_message(
    app: &axum::Router,
    thread: &str,
    message: &str,
    model: Option<&str>,
) -> axum::response::Response {
    let mut payload = serde_json::json!({ "message": message });
    if let Some(model) = model {
        payload["model"] = serde_json::Value::String(model.to_owned());
    }
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{thread}/messages"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).expect("响应体是 JSON")
}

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

fn run_id_from(response: &axum::response::Response) -> String {
    response
        .headers()
        .get(header::CONTENT_LOCATION)
        .expect("必须有 Content-Location")
        .to_str()
        .unwrap()
        .rsplit('/')
        .next()
        .expect("location 末尾是 run_id")
        .to_owned()
}

/// issue #244：`system_defaults` 暴露展开后的角色 key，前端 `SystemDefaults` 直接读。
#[tokio::test]
async fn get_models_exposes_role_defaults() {
    let catalog = r#"
    {
      "default": "echo",
      "background": "alpha",
      "compaction": "beta",
      "fetch": "alpha",
      "fallback": ["beta"],
      "models": [
        {"key":"echo","display_name":"Echo (dev)","provider":"local",
         "model_id":"echo","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"alpha","display_name":"Alpha","provider":"local",
         "model_id":"alpha","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"beta","display_name":"Beta","provider":"local",
         "model_id":"beta","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]}
      ],
      "providers": {"local": {"base_url":"","api_key_env":"UNUSED"}}
    }
    "#;
    let response = app_with_catalog(catalog)
        .oneshot(
            Request::builder()
                .uri("/api/v1/models")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["system_defaults"]["default_model"], "echo");
    assert_eq!(json["system_defaults"]["background_model"], "alpha");
    assert_eq!(json["system_defaults"]["compaction_model"], "beta");
    assert_eq!(json["system_defaults"]["fetch_model"], "alpha");
    assert_eq!(json["system_defaults"]["fallback_models"], json!(["beta"]));
}

#[tokio::test]
async fn get_models_returns_contract_shape() {
    let response = app_with_catalog(catalog_json())
        .oneshot(
            Request::builder()
                .uri("/api/v1/models")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;

    assert_eq!(json["plan_tier"], 0);
    assert_eq!(json["default"], "echo");
    // P0.4：`models` 改成前端要的分组 map；旧的扁平数组平移到 `catalog`。
    assert!(
        json["models"].is_object(),
        "models 必须是 {{provider: {{models: []}}}}: {json}"
    );
    assert_eq!(
        json["models"]["local"]["models"],
        json!(["echo", "alpha", "beta", "premium"])
    );
    assert_eq!(json["models"]["cloud"]["models"], json!(["cloud"]));
    assert_eq!(json["model_metadata"]["echo"]["provider"], "local");
    assert_eq!(json["model_metadata"]["premium"]["tier"], 3);
    assert_eq!(json["system_defaults"]["default_model"], "echo");
    let models = json["catalog"].as_array().expect("catalog 必须是数组");
    let keys: Vec<&str> = models
        .iter()
        .map(|model| model["key"].as_str().unwrap())
        .collect();
    assert!(
        !keys.contains(&"hidden"),
        "visible:false 不该返回：{keys:?}"
    );

    let premium = models
        .iter()
        .find(|model| model["key"] == "premium")
        .unwrap();
    assert_eq!(premium["locked"], true, "tier 3 + plan 0 必须锁");
    let cloud = models.iter().find(|model| model["key"] == "cloud").unwrap();
    assert_eq!(cloud["available"], false, "key 缺失应标 available:false");
    let echo = models.iter().find(|model| model["key"] == "echo").unwrap();
    assert_eq!(echo["available"], true);
}

#[tokio::test]
async fn post_with_unknown_model_is_400_model_unavailable() {
    let response = post_message(
        &app_with_catalog(catalog_json()),
        THREAD,
        "hi",
        Some("nope"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "model_unavailable");
    assert_eq!(json["detail"]["reason"], "unknown");
    assert_eq!(json["detail"]["model"], "nope");
}

#[tokio::test]
async fn post_with_locked_model_is_400() {
    let response = post_message(
        &app_with_catalog(catalog_json()),
        THREAD,
        "hi",
        Some("premium"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "model_unavailable");
    assert_eq!(json["detail"]["reason"], "locked");
    let message = json["detail"]["message"].as_str().unwrap();
    assert!(message.contains("tier 3"), "应说明套餐要求：{message}");
}

#[tokio::test]
async fn post_with_missing_provider_key_is_400_not_echo() {
    let response = post_message(
        &app_with_catalog(catalog_json()),
        THREAD,
        "hi",
        Some("cloud"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "密钥缺失不能静默降级到 echo"
    );
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "model_unavailable");
    assert_eq!(json["detail"]["reason"], "key_missing");
}

#[tokio::test]
async fn post_uses_catalog_default_and_runs_a_turn() {
    let app = app_with_catalog(catalog_json());
    let response = post_message(&app, THREAD, "你好", None).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let run_id = run_id_from(&response);

    let stream = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/threads/{THREAD}/events?run_id={run_id}"))
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let text = String::from_utf8_lossy(&stream.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    assert!(
        text.contains("event: turn_completed"),
        "默认模型应真的跑完一个回合：{text}"
    );
    assert!(text.contains("收到：你好"), "正文没进 item：{text}");
}

/// issue #30：已存在的线程可以在发送时换模型（不再 409），下一回合用新模型。
#[tokio::test]
async fn switching_model_on_existing_thread_is_accepted_and_persisted() {
    let state = state_with_catalog(catalog_json());
    let app = roostbot_api::router(state.clone());

    let first = post_message(&app, THREAD, "你好", Some("alpha")).await;
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    wait_for_finished_turns(&state, thread_id(), 1).await;

    let second = post_message(&app, THREAD, "再说一次", Some("beta")).await;
    assert_eq!(second.status(), StatusCode::ACCEPTED, "切换模型不再是冲突");
    wait_for_finished_turns(&state, thread_id(), 2).await;

    // 读接口要能看到线程当前（切换后）的模型，顶层与 settings 两个视图都在。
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
    let json = body_json(response).await;
    assert_eq!(json["thread"]["settings"]["model"], "beta");
    assert_eq!(json["llm_model"], "beta");
}

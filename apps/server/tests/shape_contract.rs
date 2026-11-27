//! P0.0 形状契约：`contract/fixtures/<module>.json` 是**前端期望**的响应样本
//! （手写自 dsalpha 的 TS interface，不是从我们的代码生成），这里断言
//! "我们的真实响应 keys ⊇ fixture 的 required keys"。
//!
//! 规则：
//! - 对象：fixture 的每个键都必须在响应里；少了就是红；
//! - 数组：fixture 只给一个元素时，响应数组的**每个**元素都要满足它；
//! - 标量：比类型（string / number / boolean）；
//! - `null`：只要求字段存在（前端类型多可空，值不限定）；
//! - 多字段允许：响应可以有 fixture 没列的键（向后兼容的加字段不算破坏）。
//!
//! fixture 的 `optional` 段只是记录（P2/P3 的目标字段），本测试不校验。

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, ModelCatalog, router};
use roostbot_core::{ComputerId, Env, Settings};
use roostbot_store::{ComputerKind, NewComputer, ResourceTier};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "Bearer shape-contract";

/// 进 fixtures 目录：`apps/server/` → 仓库根 `contract/fixtures/`。
fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contract/fixtures")
        .join(format!("{name}.json"))
}

fn load_fixture(name: &str) -> Value {
    let path = fixture_path(name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读不到 fixture {}: {err}", path.display()));
    let document: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("fixture {} 不是合法 JSON: {err}", path.display()));
    document
        .get("required")
        .cloned()
        .unwrap_or_else(|| panic!("fixture {name} 必须有 required 段"))
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// 递归断言 `actual` 满足 `required` 的形状。错误信息带 JSON 路径，红了能直接定位。
fn check_shape(actual: &Value, required: &Value, path: &str) -> Result<(), String> {
    match required {
        // 前端类型可空：只要求字段存在（父级对象循环已经保证），值不限定。
        Value::Null => Ok(()),
        Value::Object(fields) => {
            let object = actual
                .as_object()
                .ok_or_else(|| format!("{path}: 期望对象，实际 {}", kind(actual)))?;
            for (key, expected) in fields {
                let child = object
                    .get(key)
                    .ok_or_else(|| format!("{path}.{key}: 缺字段（前端会读到 undefined）"))?;
                check_shape(child, expected, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        Value::Array(elements) => {
            let array = actual
                .as_array()
                .ok_or_else(|| format!("{path}: 期望数组，实际 {}", kind(actual)))?;
            if let Some(element) = elements.first() {
                for (index, child) in array.iter().enumerate() {
                    check_shape(child, element, &format!("{path}[{index}]"))?;
                }
            }
            Ok(())
        }
        scalar => {
            let expected = kind(scalar);
            let found = kind(actual);
            if expected == found {
                Ok(())
            } else {
                Err(format!("{path}: 期望 {expected}，实际 {found}"))
            }
        }
    }
}

struct Harness {
    app: Router,
    state: AppState,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            data_dir: dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let state = AppState::builder(settings, None)
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
        }
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, TOKEN);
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
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes()
            .to_vec();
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
        (status, json)
    }

    async fn create_thread(&self) -> Value {
        let (status, body) = self
            .send(
                "POST",
                "/api/v1/threads",
                Some(json!({ "title": "第一轮对话" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建线程失败: {body}");
        body
    }
}

fn assert_fixture(name: &str, response: &Value) {
    let required = load_fixture(name);
    if let Err(err) = check_shape(response, &required, "$") {
        panic!("[{name}] 形状契约不满足: {err}\n实际响应: {response}");
    }
}

// ---------------------------------------------------------------- fixture 自检

#[test]
fn every_fixture_parses_and_names_its_endpoint() {
    for name in [
        "features",
        "thread-list",
        "thread-detail",
        "workspace-list",
        "computer-list",
        "room-list",
        "models",
    ] {
        let document = load_fixture(name);
        assert!(document.is_object(), "{name}.json 的 required 必须是对象");
        let raw = std::fs::read_to_string(fixture_path(name)).expect("读 fixture");
        let parsed: Value = serde_json::from_str(&raw).expect("fixture 是 JSON");
        assert!(
            parsed["endpoint"].as_str().is_some_and(|s| !s.is_empty()),
            "{name}.json 缺少 endpoint（记录它对应哪个前端调用）"
        );
        assert!(
            parsed["source"].as_str().is_some_and(|s| !s.is_empty()),
            "{name}.json 缺少 source（记录它手写自哪个 TS interface）"
        );
    }
}

#[test]
fn checker_rejects_a_missing_field() {
    let required = json!({ "threads": [{ "thread_id": "x", "title": "t" }] });
    let good = json!({ "threads": [{ "thread_id": "x", "title": "t" }] });
    assert!(check_shape(&good, &required, "$").is_ok());

    let missing = json!({ "threads": [{ "thread_id": "x" }] });
    let err = check_shape(&missing, &required, "$").expect_err("缺字段必须红");
    assert!(
        err.contains("threads[0].title"),
        "错误信息要带路径，实际: {err}"
    );
}

#[test]
fn checker_allows_extra_fields_but_rejects_wrong_types() {
    let required = json!({ "ok": true });
    let extra = json!({ "ok": false, "added_later": 1 });
    assert!(check_shape(&extra, &required, "$").is_ok(), "多字段允许");

    let wrong = json!({ "ok": "yes" });
    let err = check_shape(&wrong, &required, "$").expect_err("类型不符必须红");
    assert!(err.contains("期望 boolean"), "实际: {err}");
}

#[test]
fn checker_tolerates_nullable_fixture_values() {
    // fixture 里写 null = 前端类型可空：先要求键存在，值不限定。
    let required = json!({ "title": null });
    assert!(check_shape(&json!({ "title": null }), &required, "$").is_ok());
    assert!(check_shape(&json!({ "title": "x" }), &required, "$").is_ok());
    assert!(check_shape(&json!({}), &required, "$").is_err());
}

// ---------------------------------------------------------------- 各模块

#[tokio::test]
async fn features_response_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/v1/features", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_fixture("features", &body);
}

#[tokio::test]
async fn thread_list_response_matches_fixture() {
    let harness = Harness::new();
    harness.create_thread().await;
    let (status, body) = harness.send("GET", "/api/v1/threads", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_fixture("thread-list", &body);
}

#[tokio::test]
async fn thread_detail_response_matches_fixture() {
    let harness = Harness::new();
    let created = harness.create_thread().await;
    let thread_id = created["thread_id"]
        .as_str()
        .expect("201 响应必须带 thread_id");
    let (status, body) = harness
        .send("GET", &format!("/api/v1/threads/{thread_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_fixture("thread-detail", &body);
}

#[tokio::test]
async fn workspace_list_response_matches_fixture() {
    let harness = Harness::new();
    // 先造一个 Home：前端打开对话页时也是这么用的（POST /workspaces/home）。
    let (status, home) = harness.send("POST", "/api/v1/workspaces/home", None).await;
    assert_eq!(status, StatusCode::OK, "建 Home 失败: {home}");
    let (status, body) = harness.send("GET", "/api/v1/workspaces", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_fixture("workspace-list", &body);
}

/// 电脑列表：**必须真有一台机器**，否则 `computers: []` 会让数组断言空转通过。
///
/// 直接往存储里种一行（不走 `POST /computers`）：这里只要形状，不需要 provider；
/// `status = creating` 也让运行时字段（arch/disk/…）落在诚实的那一侧——`null`。
#[tokio::test]
async fn computer_list_response_matches_fixture() {
    let harness = Harness::new();
    // 令牌派生的 user_id 从 Home 的 owner_id 拿，避免再抄一份 "user-<token>" 的规则。
    let (status, home) = harness.send("POST", "/api/v1/workspaces/home", None).await;
    assert_eq!(status, StatusCode::OK, "建 Home 失败: {home}");
    let owner_id = home["owner_id"].as_str().expect("Home 必须有 owner_id");
    harness
        .state
        .stores
        .computers
        .create(NewComputer {
            id: ComputerId::now(),
            user_id: owner_id.to_owned(),
            kind: ComputerKind::Docker,
            name: "形状契约机器".to_owned(),
            description: None,
            resource_tier: ResourceTier::Standard,
            is_always_on: false,
            os_platform: None,
            os_image: None,
            region: None,
            root_dir: roostbot_api::computers::DEFAULT_ROOT_DIR.to_owned(),
            provider_config: json!({}),
        })
        .await
        .expect("种一台机器");

    let (status, body) = harness.send("GET", "/api/v1/computers", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["computers"].as_array().map(Vec::len),
        Some(1),
        "种了一台就必须列出一台: {body}"
    );
    assert_fixture("computer-list", &body);
}

/// 房间列表：先建一个房间，理由同上（空的 `rooms: []` 会让断言空转）。
#[tokio::test]
async fn room_list_response_matches_fixture() {
    let harness = Harness::new();
    let (status, room) = harness
        .send(
            "POST",
            "/api/v1/rooms",
            Some(json!({ "name": "形状契约房间" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建房间失败: {room}");
    let (status, body) = harness.send("GET", "/api/v1/rooms", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["rooms"].as_array().map(Vec::len),
        Some(1),
        "建了一个房间就必须列出一个: {body}"
    );
    assert_fixture("room-list", &body);
}

#[tokio::test]
async fn models_response_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/v1/models", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_fixture("models", &body);
}

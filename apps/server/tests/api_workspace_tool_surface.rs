//! 工作区工具面配置的契约测试（issue #193 / ADR 0031）。
//!
//! 覆盖 `GET` / `PUT /api/v1/workspaces/{id}/tool-surface` 的状态码、响应体与
//! 关键响应头，以及写入时的强校验（未知名 / 冲突 / 未知暴露模式 / 归属）。
//!
//! 不连数据库：`AppState::new(settings, None)` 落到内存存储，工具面配置存在
//! 内存里的 `workspace_tool_settings` 等价物（删工作区会一起清掉）。

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, router};
use roostbot_core::{Env, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";

struct Harness {
    app: axum::Router,
    /// 活着的时候目录存在，丢的时候清理（测试里不需要读它，前缀下划线避免 dead_code）。
    _dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let app = router(AppState::new(settings, None));
        Self {
            app,
            _dir: data_dir,
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        let body = match body {
            Some(json) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response: Response = self
            .app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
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
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("响应体必须是 JSON")
        };
        (status, headers, json)
    }

    async fn create_workspace(&self, token: &str, name: &str) -> String {
        let (status, _, workspace) = self
            .send(
                "POST",
                "/api/v1/workspaces",
                token,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建工作区失败: {workspace}");
        workspace["id"]
            .as_str()
            .expect("workspace 必须带 id")
            .to_owned()
    }
}

fn surface_uri(workspace_id: &str) -> String {
    format!("/api/v1/workspaces/{workspace_id}/tool-surface")
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

// ---------------------------------------------------------------- 读

#[tokio::test]
async fn get_returns_the_defaults_before_anything_is_saved() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, headers, body) = harness
        .send("GET", &surface_uri(&workspace_id), ALICE, None)
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    // 契约：只读接口回 JSON。
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(body["workspace_id"], workspace_id);
    assert_eq!(body["enabled_tools"], json!([]));
    assert_eq!(body["disabled_tools"], json!([]));
    assert_eq!(body["enabled_mcp_servers"], json!([]));
    assert_eq!(
        body["tool_exposure_mode"], "detailed",
        "没配过 = 今天的行为（原样描述）"
    );
}

#[tokio::test]
async fn another_users_workspace_is_404() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, body) = harness
        .send("GET", &surface_uri(&workspace_id), BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不能泄露存在性: {body}");
    // 错误体的 `detail` 恒为对象（`{"message": …}`），不是裸字符串。
    assert_eq!(body["detail"]["message"], "工作区不存在");
}

#[tokio::test]
async fn unknown_workspace_id_is_404() {
    let harness = Harness::new();
    let (status, _, _) = harness
        .send(
            "GET",
            &surface_uri("01a2f000-0000-7000-8000-000000000000"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- 写

#[tokio::test]
async fn put_then_get_round_trips_the_configuration() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, headers, written) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({
                "disabled_tools": ["execute_code"],
                "tool_exposure_mode": "compact"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{written}");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(written["workspace_id"], workspace_id);
    assert_eq!(written["disabled_tools"], json!(["execute_code"]));
    assert_eq!(written["tool_exposure_mode"], "compact");
    // 没传的字段是默认值，不是"上一份的残留"：整份覆盖。
    assert_eq!(written["enabled_tools"], json!([]));
    assert_eq!(written["enabled_mcp_servers"], json!([]));

    let (status, _, read_back) = harness
        .send("GET", &surface_uri(&workspace_id), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{read_back}");
    assert_eq!(read_back, written, "GET 必须逐字回到 PUT 的结果");
}

#[tokio::test]
async fn put_replaces_the_whole_document() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, _) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "enabled_tools": ["read_file", "grep"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, replaced) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "disabled_tools": ["execute_code"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{replaced}");
    assert_eq!(
        replaced["enabled_tools"],
        json!([]),
        "整份覆盖：上一份的白名单不保留"
    );
    assert_eq!(replaced["disabled_tools"], json!(["execute_code"]));
}

#[tokio::test]
async fn names_are_trimmed_and_deduped() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, body) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "disabled_tools": ["  execute_code ", "execute_code", "  "] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disabled_tools"], json!(["execute_code"]));
}

#[tokio::test]
async fn unknown_tool_is_a_400_with_a_stable_code() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, body) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "disabled_tools": ["no_such_tool"] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "unknown_tool");
    assert_eq!(body["detail"]["name"], "no_such_tool");
}

#[tokio::test]
async fn same_name_in_both_lists_is_a_400() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, body) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({
                "enabled_tools": ["read_file"],
                "disabled_tools": ["read_file"]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "tool_conflict");
    assert_eq!(body["detail"]["name"], "read_file");
}

#[tokio::test]
async fn unknown_mcp_server_is_a_400() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, body) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "enabled_mcp_servers": ["no_such_server"] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "unknown_mcp_server");
}

#[tokio::test]
async fn unknown_exposure_mode_is_a_400() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    // 预设词表里的 `summary` 在工作区这一层不合法：两个层面的词表在这里不混用。
    let (status, _, body) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "tool_exposure_mode": "summary" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "unknown_exposure_mode");
    assert_eq!(body["detail"]["value"], "summary");
}

#[tokio::test]
async fn unknown_field_is_rejected_instead_of_silently_dropped() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, body) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "disabled_tool": ["read_file"] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "invalid_body");
}

#[tokio::test]
async fn malformed_json_is_a_400_with_the_same_error_shape() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    // 截断的 JSON：axum 的默认拒绝是纯文本 400，前端只读 `body.detail.message`，
    // 所以这里必须自己映射成统一错误体。
    let request = Request::builder()
        .method("PUT")
        .uri(surface_uri(&workspace_id))
        .header(header::AUTHORIZATION, ALICE)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"disabled_tools":"#))
        .expect("构造请求");
    let response: Response = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("路由不应 panic");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("错误体也必须是 JSON");
    assert_eq!(code_of(&body), "invalid_body");
}

#[tokio::test]
async fn another_user_cannot_write_the_configuration() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, _) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            BOB,
            Some(json!({ "disabled_tools": ["execute_code"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 确认没有写进去。
    let (_, _, body) = harness
        .send("GET", &surface_uri(&workspace_id), ALICE, None)
        .await;
    assert_eq!(body["disabled_tools"], json!([]));
}

// ---------------------------------------------------------------- 级联

#[tokio::test]
async fn deleting_the_workspace_drops_its_configuration() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "研究").await;

    let (status, _, _) = harness
        .send(
            "PUT",
            &surface_uri(&workspace_id),
            ALICE,
            Some(json!({ "disabled_tools": ["execute_code"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = harness
        .send(
            "DELETE",
            &format!("/api/v1/workspaces/{workspace_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = harness
        .send("GET", &surface_uri(&workspace_id), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "工作区没了，配置也不该还在");
}

// ---------------------------------------------------------------- 路由清单

#[tokio::test]
async fn routes_are_in_the_declared_contract() {
    let declared: Vec<(String, String)> = roostbot_api::contract::declared()
        .into_iter()
        .map(|(method, path)| (method.to_owned(), path.to_owned()))
        .collect();
    for method in ["GET", "PUT"] {
        let pair = (
            method.to_owned(),
            "/api/v1/workspaces/{workspace_id}/tool-surface".to_owned(),
        );
        assert!(
            declared.contains(&pair),
            "{method} /workspaces/{{workspace_id}}/tool-surface 必须在 --dump-routes 里"
        );
    }
}

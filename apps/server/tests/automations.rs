//! 自动化 HTTP 契约测试：全部离网（内存存储），不依赖数据库。
//!
//! 覆盖批次 07 的 13 条路由、v1 的 `unsupported_target` 边界、cron 错误码，
//! 以及"自己的自动化自己的线程"这条归属规则。

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use chrono::{Datelike, Timelike};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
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
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join("roostbot-automation-tests"),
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
    thread_id: ThreadId,
}

impl Harness {
    async fn new() -> Self {
        let state = AppState::new(test_settings(), None);
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::now(),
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
        let app = roostbot_api::router(state);
        Self { app, thread_id }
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

    async fn create(&self, token: &str, cron: &str) -> Value {
        let (status, headers, body) = self
            .call(
                Method::POST,
                "/api/v1/automations",
                token,
                Some(json!({
                    "target_kind": "thread",
                    "target_id": self.thread_id.to_string(),
                    "cron": cron,
                    "prompt": "到点提醒我复盘",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "创建失败: {body}");
        assert!(
            headers.contains_key(header::CONTENT_LOCATION),
            "创建类接口必须回 Content-Location"
        );
        body
    }
}

fn automation_id(body: &Value) -> String {
    body["id"].as_str().expect("响应带 id").to_owned()
}

fn next_run(body: &Value) -> chrono::DateTime<chrono::Utc> {
    let raw = body["next_run_at"].as_str().expect("next_run_at 是字符串");
    chrono::DateTime::parse_from_rfc3339(raw)
        .expect("next_run_at 是 RFC 3339")
        .with_timezone(&chrono::Utc)
}

// ---------------------------------------------------------------- 13 条路由

#[test]
fn all_thirteen_automation_routes_are_declared() {
    let declared: std::collections::HashSet<(String, String)> = roostbot_api::contract::declared()
        .into_iter()
        .map(|(method, path)| (method.to_owned(), path.to_owned()))
        .collect();
    for (method, path) in [
        ("GET", "/api/v1/automations"),
        ("POST", "/api/v1/automations"),
        ("DELETE", "/api/v1/automations/{automation_id}"),
        ("PATCH", "/api/v1/automations/{automation_id}"),
        ("GET", "/api/v1/automations/{automation_id}/executions"),
        (
            "POST",
            "/api/v1/automations/{automation_id}/executions/{execution_id}/dismiss",
        ),
        (
            "POST",
            "/api/v1/automations/{automation_id}/executions/{execution_id}/skip",
        ),
        ("POST", "/api/v1/automations/{automation_id}/pause"),
        ("POST", "/api/v1/automations/{automation_id}/resume"),
        ("POST", "/api/v1/automations/{automation_id}/trigger"),
        ("PUT", "/api/v1/automations/delivery-default"),
        ("GET", "/api/v1/automations/delivery-options"),
        ("GET", "/api/v1/automations/executions"),
    ] {
        assert!(
            declared.contains(&(method.to_owned(), path.to_owned())),
            "契约路由未声明: {method} {path}"
        );
    }
}

#[tokio::test]
async fn create_computes_next_run_for_three_crons() {
    let harness = Harness::new().await;

    // 1) 每 15 分钟：下一次的分钟一定是 15 的倍数。
    let body = harness.create(OWNER_TOKEN, "*/15 * * * *").await;
    let next = next_run(&body);
    assert_eq!(next.minute() % 15, 0, "*/15 的分钟必须对齐: {next}");
    assert_eq!(next.second(), 0);
    assert_eq!(body["target_kind"], "thread");
    assert_eq!(body["enabled"], true);
    assert_eq!(body["user_id"], user_id(OWNER_TOKEN));

    // 2) 每天 09:00。
    let body = harness.create(OWNER_TOKEN, "0 9 * * *").await;
    let next = next_run(&body);
    assert_eq!((next.hour(), next.minute()), (9, 0));

    // 3) 每月 1 日 00:00。
    let body = harness.create(OWNER_TOKEN, "0 0 1 * *").await;
    let next = next_run(&body);
    assert_eq!((next.day(), next.hour(), next.minute()), (1, 0, 0));
}

#[tokio::test]
async fn list_returns_created_items() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;

    let (status, _, body) = harness
        .call(Method::GET, "/api/v1/automations", OWNER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["id"], created["id"]);
    assert_eq!(body["next_cursor"], Value::Null);
}

#[tokio::test]
async fn pause_sets_enabled_false_and_resume_recomputes() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);

    let (status, _, paused) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/pause"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(paused["enabled"], false);
    assert_eq!(paused["next_run_at"], Value::Null, "暂停必须清空调度指针");

    let (status, _, resumed) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/resume"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed["enabled"], true);
    assert!(
        resumed["next_run_at"].is_string(),
        "恢复必须重算 next_run_at"
    );
}

#[tokio::test]
async fn patch_updates_cron_and_recomputes_next_run() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);

    let (status, _, updated) = harness
        .call(
            Method::PATCH,
            &format!("/api/v1/automations/{id}"),
            OWNER_TOKEN,
            Some(json!({ "cron": "*/30 * * * *", "prompt": "换个说法" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["cron"], "*/30 * * * *");
    assert_eq!(updated["prompt"], "换个说法");
    assert_eq!(next_run(&updated).minute() % 30, 0);
}

#[tokio::test]
async fn delete_removes_and_then_404s() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);

    let (status, _, body) = harness
        .call(
            Method::DELETE,
            &format!("/api/v1/automations/{id}"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);

    let (status, _, body) = harness
        .call(
            Method::DELETE,
            &format!("/api/v1/automations/{id}"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "automation_not_found");
}

#[tokio::test]
async fn trigger_creates_execution_and_lists_it() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);

    let (status, headers, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/trigger"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["status"], "pending");
    assert!(body["execution_id"].is_string());
    assert!(headers.contains_key(header::CONTENT_LOCATION));
    let execution_id = body["execution_id"].as_str().unwrap().to_owned();

    // 自动化维度。
    let (status, _, body) = harness
        .call(
            Method::GET,
            &format!("/api/v1/automations/{id}/executions"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["trigger_kind"], "manual");
    assert_eq!(body["items"][0]["id"], execution_id);

    // 用户维度。
    let (status, _, body) = harness
        .call(
            Method::GET,
            "/api/v1/automations/executions",
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn skip_and_dismiss_are_idempotent() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);
    let (_, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/trigger"),
            OWNER_TOKEN,
            None,
        )
        .await;
    let execution_id = body["execution_id"].as_str().unwrap().to_owned();

    let (status, _, skipped) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/executions/{execution_id}/skip"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(skipped["status"], "skipped");

    // 再 dismiss 不覆盖 skip（终态幂等）。
    let (status, _, dismissed) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/executions/{execution_id}/dismiss"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dismissed["status"], "skipped");

    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!(
                "/api/v1/automations/{id}/executions/018f0000-0000-7000-8000-000000000000/skip"
            ),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "execution_not_found");
}

#[tokio::test]
async fn delivery_options_and_default() {
    let harness = Harness::new().await;

    let (status, _, body) = harness
        .call(
            Method::GET,
            "/api/v1/automations/delivery-options",
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["default"], "thread");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], "thread");
    assert_eq!(items[0]["available"], true);
    assert_eq!(items[1]["id"], "bot");
    assert_eq!(items[1]["available"], false, "v1 的 bot 投递必须标不可用");

    let (status, _, body) = harness
        .call(
            Method::PUT,
            "/api/v1/automations/delivery-default",
            OWNER_TOKEN,
            Some(json!({ "delivery": "thread" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["delivery"], "thread");

    let (status, _, body) = harness
        .call(
            Method::PUT,
            "/api/v1/automations/delivery-default",
            OWNER_TOKEN,
            Some(json!({ "delivery": "bot" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_delivery");
}

// ---------------------------------------------------------------- 错误边界

#[tokio::test]
async fn bot_target_returns_400_unsupported_target() {
    let harness = Harness::new().await;
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(json!({
                "target_kind": "bot",
                "target_id": harness.thread_id.to_string(),
                "cron": "*/5 * * * *",
                "prompt": "派活",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "unsupported_target");
    assert_eq!(body["detail"]["hint"], "v1 只支持 thread");
    // 错误契约：detail 必须是对象且一定带 message（dsalpha 的 transport 只读它）。
    assert!(
        body["detail"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "detail 缺 message: {body}"
    );
}

#[tokio::test]
async fn invalid_cron_returns_400_invalid_cron() {
    let harness = Harness::new().await;
    for cron in ["* * * *", "60 * * * *", "*/0 * * * *", "1-5 * * * *"] {
        let (status, _, body) = harness
            .call(
                Method::POST,
                "/api/v1/automations",
                OWNER_TOKEN,
                Some(json!({
                    "target_kind": "thread",
                    "target_id": harness.thread_id.to_string(),
                    "cron": cron,
                    "prompt": "x",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "cron={cron}");
        assert_eq!(body["detail"]["code"], "invalid_cron", "cron={cron}");
    }
}

#[tokio::test]
async fn ownership_is_enforced_across_all_mutations() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);

    // 别人的列表为空。
    let (status, _, body) = harness
        .call(Method::GET, "/api/v1/automations", OTHER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 0);

    for (method, uri) in [
        (Method::PATCH, format!("/api/v1/automations/{id}")),
        (Method::DELETE, format!("/api/v1/automations/{id}")),
        (Method::POST, format!("/api/v1/automations/{id}/pause")),
        (Method::POST, format!("/api/v1/automations/{id}/resume")),
        (Method::POST, format!("/api/v1/automations/{id}/trigger")),
        (Method::GET, format!("/api/v1/automations/{id}/executions")),
    ] {
        let body = (method == Method::PATCH).then(|| json!({ "prompt": "劫持" }));
        let (status, _, response) = harness.call(method.clone(), &uri, OTHER_TOKEN, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        assert_eq!(
            response["detail"]["code"], "automation_not_found",
            "{method} {uri}"
        );
    }

    // 建自动化时目标线程必须属于自己：别人的线程 403，不存在的线程 404。
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OTHER_TOKEN,
            Some(json!({
                "target_kind": "thread",
                "target_id": harness.thread_id.to_string(),
                "cron": "*/5 * * * *",
                "prompt": "x",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"]["code"], "automation_forbidden");

    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(json!({
                "target_kind": "thread",
                "target_id": ThreadId::now().to_string(),
                "cron": "*/5 * * * *",
                "prompt": "x",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "thread_not_found");
}

#[tokio::test]
async fn patch_rejects_bot_target_kind() {
    let harness = Harness::new().await;
    let created = harness.create(OWNER_TOKEN, "*/5 * * * *").await;
    let id = automation_id(&created);
    let (status, _, body) = harness
        .call(
            Method::PATCH,
            &format!("/api/v1/automations/{id}"),
            OWNER_TOKEN,
            Some(json!({ "target_kind": "bot" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "unsupported_target");
}

#[tokio::test]
async fn create_paused_automation_has_no_next_run() {
    let harness = Harness::new().await;
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(json!({
                "target_kind": "thread",
                "target_id": harness.thread_id.to_string(),
                "cron": "*/5 * * * *",
                "prompt": "先别跑",
                "enabled": false,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["next_run_at"], Value::Null);
    // 暂停状态不推进调度：再查一次列表也不该出现 next_run_at。
    let (_, _, listed) = harness
        .call(Method::GET, "/api/v1/automations", OWNER_TOKEN, None)
        .await;
    assert_eq!(listed["items"][0]["next_run_at"], Value::Null);
}

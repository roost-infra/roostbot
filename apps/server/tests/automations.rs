//! 自动化 HTTP 契约测试：全部离网（内存存储），不依赖数据库。
//!
//! 覆盖 13 条路由、前端 `AutomationPayload` 的创建/更新、cron 时区换算、
//! once / price / connector 的边界、501 投递、列表形状与归属。

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use chrono::{Datelike, Timelike};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings, WorkspaceId};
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
    workspace_id: WorkspaceId,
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
            .expect("内存工作区存储建工作区失败");
        let app = roostbot_api::router(state);
        Self { app, workspace_id }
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

    /// 前端 `AutomationPayload` 的最小形状。
    fn payload(&self) -> Value {
        json!({
            "name": "每日复盘",
            "description": "每天九点总结",
            "trigger_type": "cron",
            "cron_expression": "0 9 * * *",
            "timezone": "America/New_York",
            "instruction": "总结一下",
            "workspace_id": self.workspace_id.to_string(),
            "bot_id": null,
            "thread_strategy": "new",
            "max_failures": 3,
            "delivery_config": {"methods": ["thread"]},
        })
    }

    async fn create(&self, body: Value) -> Value {
        let (status, headers, body) = self
            .call(Method::POST, "/api/v1/automations", OWNER_TOKEN, Some(body))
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
    body["automation_id"]
        .as_str()
        .expect("响应带 automation_id")
        .to_owned()
}

fn next_run(body: &Value) -> chrono::DateTime<chrono::Utc> {
    let raw = body["next_run_at"].as_str().expect("next_run_at 是字符串");
    chrono::DateTime::parse_from_rfc3339(raw)
        .expect("next_run_at 是 RFC 3339")
        .with_timezone(&chrono::Utc)
}

// ---------------------------------------------------------------- 路由声明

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

// ---------------------------------------------------------------- 创建 / 形状

#[tokio::test]
async fn create_accepts_the_frontend_payload_and_returns_the_automation_shape() {
    let harness = Harness::new().await;
    let body = harness.create(harness.payload()).await;

    assert!(body["automation_id"].is_string());
    assert_eq!(body["name"], "每日复盘");
    assert_eq!(body["description"], "每天九点总结");
    assert_eq!(body["trigger_type"], "cron");
    assert_eq!(body["cron_expression"], "0 9 * * *");
    assert_eq!(body["timezone"], "America/New_York");
    assert_eq!(body["instruction"], "总结一下");
    assert_eq!(body["thread_strategy"], "new");
    assert_eq!(body["status"], "active");
    assert_eq!(body["max_failures"], 3);
    assert_eq!(body["failure_count"], 0);
    assert_eq!(body["last_execution"], Value::Null);
    assert_eq!(body["price_monitor_ready"], true);
    assert!(!body["next_run_at"].is_null());
}

#[tokio::test]
async fn create_computes_next_run_on_the_automation_clock() {
    let harness = Harness::new().await;
    let body = harness.create(harness.payload()).await;
    let next = next_run(&body);
    assert!(next > chrono::Utc::now(), "下一次必须在未来");
    let timezone = roostbot_store::parse_timezone("America/New_York").expect("时区合法");
    let local = next.with_timezone(&timezone);
    assert_eq!(local.hour(), 9, "纽约当地 09:00");
    assert_eq!(local.minute(), 0);
}

#[tokio::test]
async fn create_with_invalid_timezone_returns_400_invalid_timezone() {
    let harness = Harness::new().await;
    let mut payload = harness.payload();
    payload["timezone"] = json!("Mars/Olympus");
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(payload),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_timezone");
}

#[tokio::test]
async fn create_once_takes_next_run_at_and_rejects_the_past() {
    let harness = Harness::new().await;
    let future = chrono::Utc::now() + chrono::TimeDelta::days(1);
    let mut payload = harness.payload();
    payload["trigger_type"] = json!("once");
    payload["cron_expression"] = Value::Null;
    payload["next_run_at"] = json!(future.to_rfc3339());
    let body = harness.create(payload).await;
    assert_eq!(body["trigger_type"], "once");
    assert_eq!(next_run(&body).timestamp(), future.timestamp());

    let mut past = harness.payload();
    past["trigger_type"] = json!("once");
    past["next_run_at"] = json!("2020-01-01T00:00:00Z");
    let (status, _, body) = harness
        .call(Method::POST, "/api/v1/automations", OWNER_TOKEN, Some(past))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_next_run_at");
}

#[tokio::test]
async fn create_price_stores_the_config_and_says_the_monitor_is_ready() {
    let harness = Harness::new().await;
    let mut payload = harness.payload();
    payload["trigger_type"] = json!("price");
    payload["cron_expression"] = Value::Null;
    payload["trigger_config"] = json!({
        "symbol": "AAPL",
        "market": "stock",
        "conditions": [{"type": "price_above", "value": 250}],
        "retrigger": {"mode": "one_shot"}
    });
    let body = harness.create(payload).await;
    assert_eq!(body["trigger_type"], "price");
    assert_eq!(body["next_run_at"], Value::Null, "price 没有排程");
    assert_eq!(body["trigger_config"]["symbol"], "AAPL");
    assert_eq!(body["price_monitor_ready"], true, "价格监控运行时已接上");

    let mut invalid = harness.payload();
    invalid["trigger_type"] = json!("price");
    invalid["trigger_config"] = json!({"symbol": "AAPL", "conditions": []});
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(invalid),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_trigger_config");
}

#[tokio::test]
async fn create_connector_trigger_returns_400_unsupported_trigger() {
    let harness = Harness::new().await;
    let mut payload = harness.payload();
    payload["trigger_type"] = json!("connector");
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(payload),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "unsupported_trigger");
}

#[tokio::test]
async fn create_with_external_delivery_method_returns_501() {
    let harness = Harness::new().await;
    let mut payload = harness.payload();
    payload["delivery_config"] = json!({"methods": ["slack"]});
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(payload),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["detail"]["code"], "delivery_unsupported");
}

#[tokio::test]
async fn legacy_cron_and_prompt_payload_map_to_the_new_columns() {
    let harness = Harness::new().await;
    let (status, _, body) = harness
        .call(
            Method::POST,
            "/api/v1/automations",
            OWNER_TOKEN,
            Some(json!({
                "target_id": null,
                "cron": "*/5 * * * *",
                "prompt": "旧字段也能建",
                "workspace_id": harness.workspace_id.to_string(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["cron_expression"], "*/5 * * * *");
    assert_eq!(body["instruction"], "旧字段也能建");
    assert_eq!(body["trigger_type"], "cron");
}

// ---------------------------------------------------------------- 列表 / 更新

#[tokio::test]
async fn list_returns_automations_and_total() {
    let harness = Harness::new().await;
    let created = harness.create(harness.payload()).await;
    let (status, _, body) = harness
        .call(Method::GET, "/api/v1/automations", OWNER_TOKEN, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    let automations = body["automations"].as_array().expect("automations 数组");
    assert_eq!(automations[0]["automation_id"], created["automation_id"]);
    assert_eq!(automations[0]["last_execution"], Value::Null);
}

#[tokio::test]
async fn patch_recomputes_next_run_and_updates_instruction() {
    let harness = Harness::new().await;
    let created = harness.create(harness.payload()).await;
    let id = automation_id(&created);
    let (status, _, body) = harness
        .call(
            Method::PATCH,
            &format!("/api/v1/automations/{id}"),
            OWNER_TOKEN,
            Some(json!({
                "cron_expression": "*/30 * * * *",
                "instruction": "换个说法",
                "timezone": "Asia/Shanghai",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cron_expression"], "*/30 * * * *");
    assert_eq!(body["instruction"], "换个说法");
    let next = next_run(&body);
    assert!(next > chrono::Utc::now());

    let (status, _, body) = harness
        .call(
            Method::PATCH,
            &format!("/api/v1/automations/{id}"),
            OWNER_TOKEN,
            Some(json!({"trigger_type": "once"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "trigger_type_immutable");
}

#[tokio::test]
async fn pause_clears_next_run_and_resume_recomputes() {
    let harness = Harness::new().await;
    let created = harness.create(harness.payload()).await;
    let id = automation_id(&created);
    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/pause"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "paused");
    assert_eq!(body["next_run_at"], Value::Null);

    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/resume"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "active");
    assert!(body["next_run_at"].is_string());
}

// ---------------------------------------------------------------- 执行记录

#[tokio::test]
async fn trigger_returns_manifest_and_executions_use_the_frontend_shape() {
    let harness = Harness::new().await;
    let created = harness.create(harness.payload()).await;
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
    assert!(headers.contains_key(header::CONTENT_LOCATION));
    assert_eq!(body["status"], "pending");
    assert_eq!(body["price_monitor_ready"], true);

    let (status, _, body) = harness
        .call(
            Method::GET,
            &format!("/api/v1/automations/{id}/executions"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let executions = body["executions"].as_array().expect("executions 数组");
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0]["status"], "pending");
    assert_eq!(executions[0]["trigger_kind"], "manual");
    assert!(executions[0]["scheduled_at"].is_string());
    assert_eq!(executions[0]["skip_reason"], Value::Null);
    assert_eq!(executions[0]["failure_reason"], Value::Null);
    assert_eq!(executions[0]["delivery_result"], Value::Null);

    let (status, _, body) = harness
        .call(
            Method::GET,
            "/api/v1/automations/executions",
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["executions"][0]["automation_name"], "每日复盘");
    assert_eq!(body["executions"][0]["trigger_type"], "cron");
}

#[tokio::test]
async fn skip_and_dismiss_are_idempotent_and_keep_the_frontend_shapes() {
    let harness = Harness::new().await;
    let created = harness.create(harness.payload()).await;
    let id = automation_id(&created);
    let (_, _, trigger) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/trigger"),
            OWNER_TOKEN,
            None,
        )
        .await;
    let execution_id = trigger["execution_id"].as_str().unwrap().to_owned();

    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/executions/{execution_id}/skip"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "skipped");
    assert_eq!(body["skip_reason"], "user");
    // 再 skip 一次幂等。
    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/executions/{execution_id}/skip"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "skipped");

    let (status, _, body) = harness
        .call(
            Method::POST,
            &format!("/api/v1/automations/{id}/executions/{execution_id}/dismiss"),
            OWNER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // dismiss 回 Automation（前端用它刷新 Needs attention）。
    assert_eq!(body["automation_id"], created["automation_id"]);
    assert!(body["last_execution"]["dismissed_at"].is_string());
}

// ---------------------------------------------------------------- 投递 / 归属

#[tokio::test]
async fn delivery_options_are_disabled_and_default_is_501() {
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
    assert_eq!(body["enabled"], false);
    assert_eq!(body["apps"], json!({}));
    assert_eq!(body["workspace_id"], Value::Null);

    let (status, _, body) = harness
        .call(
            Method::PUT,
            "/api/v1/automations/delivery-default",
            OWNER_TOKEN,
            Some(json!({
                "workspace_id": harness.workspace_id.to_string(),
                "platform": "slack",
                "address": null,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["detail"]["code"], "delivery_unsupported");
}

#[tokio::test]
async fn ownership_is_enforced_on_every_automation_route() {
    let harness = Harness::new().await;
    let created = harness.create(harness.payload()).await;
    let id = automation_id(&created);

    let (_, _, body) = harness
        .call(Method::GET, "/api/v1/automations", OTHER_TOKEN, None)
        .await;
    assert_eq!(body["automations"].as_array().unwrap().len(), 0);
    assert_eq!(body["total"], 0);

    for (method, uri) in [
        (Method::GET, format!("/api/v1/automations/{id}/executions")),
        (Method::PATCH, format!("/api/v1/automations/{id}")),
        (Method::DELETE, format!("/api/v1/automations/{id}")),
        (Method::POST, format!("/api/v1/automations/{id}/pause")),
        (Method::POST, format!("/api/v1/automations/{id}/resume")),
        (Method::POST, format!("/api/v1/automations/{id}/trigger")),
    ] {
        let body = (method == Method::PATCH).then(|| json!({ "instruction": "劫持" }));
        let (status, _, _) = harness.call(method.clone(), &uri, OTHER_TOKEN, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[tokio::test]
async fn invalid_cron_returns_400_invalid_cron() {
    let harness = Harness::new().await;
    for cron in [
        "* * * *",
        "60 * * * *",
        "*/0 * * * *",
        "5-1 * * * *",
        "1-5/2 * * * *",
        "0 0 * * L",
        "L * * * *",
    ] {
        let mut payload = harness.payload();
        payload["cron_expression"] = json!(cron);
        let (status, _, body) = harness
            .call(
                Method::POST,
                "/api/v1/automations",
                OWNER_TOKEN,
                Some(payload),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "cron={cron}");
        assert_eq!(body["detail"]["code"], "invalid_cron", "cron={cron}");
    }
}

#[tokio::test]
async fn weekday_range_and_month_end_schedules_save() {
    let harness = Harness::new().await;
    let timezone = roostbot_store::parse_timezone("America/New_York").expect("时区合法");

    let mut weekdays = harness.payload();
    weekdays["cron_expression"] = json!("0 7 * * 1-5");
    let body = harness.create(weekdays).await;
    assert_eq!(body["cron_expression"], "0 7 * * 1-5");
    let local = next_run(&body).with_timezone(&timezone);
    assert_eq!(local.hour(), 7);
    assert_eq!(local.minute(), 0);
    let dow = local.weekday().num_days_from_sunday();
    assert!(
        (1..=5).contains(&dow),
        "工作日排班的下一次必须落在周一到周五，实际 {local}"
    );

    let mut month_end = harness.payload();
    month_end["name"] = json!("月末");
    month_end["cron_expression"] = json!("30 18 L * *");
    let body = harness.create(month_end).await;
    assert_eq!(body["cron_expression"], "30 18 L * *");
    let local = next_run(&body).with_timezone(&timezone);
    assert_eq!(local.hour(), 18);
    assert_eq!(local.minute(), 30);
    let tomorrow = local
        .date_naive()
        .checked_add_days(chrono::Days::new(1))
        .expect("下一天存在");
    assert_ne!(
        tomorrow.month(),
        local.month(),
        "月末排班的下一次必须落在当月最后一天，实际 {local}"
    );
}

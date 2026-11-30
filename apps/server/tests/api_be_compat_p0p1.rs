//! BE-P0P1：dsalpha 兼容层的契约测试。
//!
//! 覆盖：`/api/auth/*` 三条别名、features 形状（P0.3）、models 形状（P0.4）、
//! 错误体 `message`、`GET /threads/{id}/turns`、`POST /threads/{id}/cancel`，
//! 以及"旧 `/api/v1/*` 路径不回归"。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::message::ToolCall;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::{Admission, AppState, EchoModel, ModelCatalog, router};
use roostbot_core::{Env, Settings, ThreadId, TurnId};
use roostbot_protocol::TurnStatus;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";

fn settings(data_dir: PathBuf) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        data_dir,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        Self::with_model(Arc::new(EchoModel))
    }

    fn with_model(model: Arc<dyn Model>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let state = AppState::builder(settings(dir.path().to_path_buf()), None)
            .with_admission(Admission::with_limit(8))
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
        }
    }

    async fn raw(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let body = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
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
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, _, bytes) = self.raw(method, uri, token, body).await;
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

    async fn create_thread(&self) -> String {
        let (status, body) = self
            .send(
                "POST",
                "/api/v1/threads",
                Some(ALICE),
                Some(json!({ "title": "兼容层测试" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建线程失败: {body}");
        body["thread_id"]
            .as_str()
            .expect("201 响应必须带 thread_id")
            .to_owned()
    }

    async fn start_turn(&self, thread_id: &str) -> TurnId {
        let (status, body) = self
            .send(
                "POST",
                &format!("/api/v1/threads/{thread_id}/messages"),
                Some(ALICE),
                Some(json!({ "message": "hi" })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "起回合失败: {body}");
        body["turn_id"]
            .as_str()
            .expect("202 必须带 turn_id")
            .parse::<TurnId>()
            .expect("turn_id 是合法 UUID")
    }
}

fn detail_message(body: &Value) -> &str {
    body["detail"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("detail 必须是带 message 的对象: {body}"))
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
                    .filter(|turn| turn.status != TurnStatus::Running)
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

async fn wait_run_status(
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    expected: TurnStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let run = state
            .stores
            .thread
            .run_for_turn(thread_id, turn_id)
            .await
            .expect("查 turn → run");
        if run.is_some_and(|run| run.status == expected) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "5s 内 run 没有进入 {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 每步睡 1 秒再要一个未知工具：让回合跨多个步骤，取消在步骤边界被检查到。
#[derive(Debug, Clone, Copy)]
struct SlowLoopModel;

#[async_trait]
impl Model for SlowLoopModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: "wait-1".to_owned(),
                name: "wait".to_owned(),
                args: json!({}),
            }],
            ..ModelResponse::default()
        })
    }
}

// ---------------------------------------------------------------- /api/auth/*

#[tokio::test]
async fn auth_models_shape_is_platform_models_and_tier_is_honest_zero() {
    let harness = Harness::new();
    let (status, body) = harness
        .send("GET", "/api/auth/models", Some(ALICE), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 本部署没有平台订阅分级：不能拿 users.plan_tier 冒充平台权益。
    assert_eq!(body["model_tier"], 0, "没有平台分级必须诚实回 0");
    assert!(body["model_tier"].is_number());
    assert_eq!(body["byok_providers"], json!([]));
    assert_eq!(body["oauth_providers"], json!([]));
    // 形状的键一个不多一个不少（PlatformModelsResponse 只有这三个字段）。
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("必须是对象")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["byok_providers", "model_tier", "oauth_providers"]);
}

#[tokio::test]
async fn auth_models_requires_a_bearer_token() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/auth/models", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body["detail"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "401 也必须带 message: {body}"
    );
}

#[tokio::test]
async fn invitations_redeem_is_honestly_not_implemented() {
    let harness = Harness::new();
    for path in ["/api/auth/invitations/redeem", "/api/v1/invitations/redeem"] {
        let (status, body) = harness
            .send(
                "POST",
                path,
                Some(ALICE),
                Some(json!({ "code": "INVITE-1" })),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}: {body}");
        assert_eq!(body["detail"]["code"], "invitations_unsupported");
        assert!(
            detail_message(&body).contains("邀请"),
            "{path}: 501 要给能读的说明: {body}"
        );
    }
}

#[tokio::test]
async fn revoke_all_connected_apps_is_idempotent_without_accounts() {
    let harness = Harness::new();
    for path in [
        "/api/auth/connected-apps/revoke-all",
        "/api/v1/connected-apps/revoke-all",
    ] {
        let (status, body) = harness.send("POST", path, Some(ALICE), None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["revoked"], 0, "没有连接账号时是幂等成功");
    }
}

// ---------------------------------------------------------------- features

#[tokio::test]
async fn features_carry_every_field_the_frontend_reads() {
    let harness = Harness::new();
    let (status, body) = harness
        .send("GET", "/api/v1/features", Some(ALICE), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let features = body["features"]
        .as_array()
        .unwrap_or_else(|| panic!("features 必须是数组: {body}"));
    assert!(!features.is_empty());
    for feature in features {
        for field in ["key", "label", "description", "tradeoffs", "enabled"] {
            assert!(feature.get(field).is_some(), "缺字段 {field}: {feature}");
        }
        assert!(feature["key"].as_str().is_some_and(|k| !k.is_empty()));
        assert!(feature["label"].as_str().is_some_and(|l| !l.is_empty()));
        assert!(
            feature["description"]
                .as_str()
                .is_some_and(|d| !d.is_empty())
        );
        assert!(feature["tradeoffs"].is_null(), "没有实验代价就诚实给 null");
        assert!(feature["enabled"].is_boolean());
        // 没有 gate / 分档概念：恒 none / null，不编造。
        assert_eq!(feature["gate"], "none");
        assert!(feature["min_tier"].is_null());
        assert!(feature["user_override"].is_null() || feature["user_override"].is_boolean());
    }
}

#[tokio::test]
async fn features_mark_unimplemented_modules_disabled() {
    let harness = Harness::new();
    let (_, body) = harness
        .send("GET", "/api/v1/features", Some(ALICE), None)
        .await;
    let features = body["features"].as_array().unwrap();
    // `market` 自原生东财源上线后默认可用（不再依赖上游配置），
    // 其余未实现的模块必须显式关掉，否则前端 fail-open 显示入口。
    for key in [
        "orders",
        "insights",
        "news",
        "calendar",
        "claude_code",
        "claude_code_runtime",
    ] {
        let feature = features
            .iter()
            .find(|feature| feature["key"] == key)
            .unwrap_or_else(|| panic!("缺少 {key} 开关，前端会 fail-open 显示入口"));
        assert_eq!(feature["enabled"], false, "{key} 必须关掉");
    }
    let market = features
        .iter()
        .find(|feature| feature["key"] == "market")
        .expect("缺少 market 开关");
    assert_eq!(market["enabled"], true, "原生数据源默认可用");
}

#[tokio::test]
async fn feature_override_returns_the_full_refreshed_list() {
    let harness = Harness::new();
    let (status, body) = harness
        .send(
            "PUT",
            "/api/v1/features/artifacts",
            Some(ALICE),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let features = body["features"]
        .as_array()
        .unwrap_or_else(|| panic!("PUT 也必须回 {{features: []}}: {body}"));
    let artifacts = features
        .iter()
        .find(|feature| feature["key"] == "artifacts")
        .expect("列表里必须有 artifacts");
    assert_eq!(artifacts["enabled"], false);
    assert_eq!(artifacts["user_override"], false);
    // 收尾：别把覆盖留给同进程的其它测试。
    let _ = harness
        .send(
            "PUT",
            "/api/v1/features/artifacts",
            Some(ALICE),
            Some(json!({ "enabled": true })),
        )
        .await;
}

// ---------------------------------------------------------------- models

#[tokio::test]
async fn models_are_grouped_for_the_model_selector() {
    let harness = Harness::new();
    let (status, body) = harness
        .send("GET", "/api/v1/models", Some(ALICE), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    // 选择器按 provider 分组渲染 <optgroup>。
    assert_eq!(
        body["models"]["local"]["models"],
        json!(["echo"]),
        "models 必须是 {{provider: {{models: []}}}}: {body}"
    );
    // 访问过滤按 metadata.provider 分组；缺了它选择器一个模型都不显示。
    assert_eq!(body["model_metadata"]["echo"]["provider"], "local");
    assert_eq!(body["model_metadata"]["echo"]["display_name"], "Echo (dev)");
    assert_eq!(body["model_metadata"]["echo"]["tier"], 0);
    assert_eq!(body["system_defaults"]["default_model"], "echo");
    // 没有对应概念的目录：诚实空值，不编造。
    assert_eq!(body["compaction_profiles"], json!({}));
    assert_eq!(body["search_providers"], json!({}));
    // provider_catalog 由 models.json 生成：非空，且每条都带接入页需要的字段。
    let provider_catalog = body["provider_catalog"]
        .as_array()
        .unwrap_or_else(|| panic!("provider_catalog 必须是数组: {body}"));
    assert!(
        !provider_catalog.is_empty(),
        "provider_catalog 不应为空: {body}"
    );
    for entry in provider_catalog {
        for field in ["provider", "display_name", "brand_key"] {
            assert!(entry[field].is_string(), "{field} 必须是字符串: {entry}");
        }
        assert!(
            matches!(
                entry["access_type"].as_str(),
                Some("api_key" | "coding_plan" | "oauth" | "local")
            ),
            "access_type 必须是前端认识的枚举: {entry}"
        );
        assert!(entry["byok_eligible"].is_boolean(), "{entry}");
    }
    // 本部署没有订阅接入：不返回编造的 coding_plan 条目（前端据此隐藏订阅组）。
    assert!(
        provider_catalog
            .iter()
            .all(|entry| entry["access_type"] != json!("coding_plan")),
        "没有 coding_plan provider 时不该编造: {body}"
    );
    let local = provider_catalog
        .iter()
        .find(|entry| entry["provider"] == json!("local"))
        .expect("目录里必须有进程内 local");
    assert_eq!(local["access_type"], json!("local"));
    assert_eq!(local["byok_eligible"], json!(false));
    // key_candidates 只列可 BYOK 的 provider，且是精确 slug。
    let candidates = body["key_candidates"]
        .as_object()
        .unwrap_or_else(|| panic!("key_candidates 必须是对象: {body}"));
    for (provider, entry) in candidates {
        assert_eq!(entry["slugs"], json!([provider]), "精确 slug: {body}");
        assert_eq!(
            entry["shared"],
            json!([provider]),
            "本部署没有跨 slug 共享: {body}"
        );
        let catalog_entry = provider_catalog
            .iter()
            .find(|row| row["provider"] == json!(provider))
            .unwrap_or_else(|| panic!("{provider} 不在 provider_catalog 里: {body}"));
        assert_eq!(catalog_entry["byok_eligible"], json!(true), "{body}");
        assert!(
            matches!(
                catalog_entry["access_type"].as_str(),
                Some("api_key" | "coding_plan")
            ),
            "只有接受 key 的接入方式才进 key_candidates: {body}"
        );
    }
}

#[tokio::test]
async fn models_metadata_is_an_honest_subset() {
    let harness = Harness::new();
    let (_, body) = harness
        .send("GET", "/api/v1/models", Some(ALICE), None)
        .await;
    let allowed = [
        "provider",
        "display_name",
        "tier",
        "context_window",
        "reasoning_efforts",
        "available",
        "locked",
    ];
    let metadata = body["model_metadata"]
        .as_object()
        .unwrap_or_else(|| panic!("model_metadata 必须是对象: {body}"));
    assert!(!metadata.is_empty(), "至少要列出目录里的 echo");
    for (model, entry) in metadata {
        for (field, value) in entry.as_object().expect("每条 metadata 是对象") {
            assert!(
                allowed.contains(&field.as_str()),
                "{model}.{field} 不在诚实子集里，别为对齐编造元数据"
            );
            assert!(!value.is_null(), "{model}.{field} 不该是 null");
        }
    }
    // 旧形状没有丢：扁平 catalog + plan_tier/default 仍在（/v1/models 兼容）。
    assert!(body["catalog"].as_array().is_some());
    assert_eq!(body["plan_tier"], 0);
    assert_eq!(body["default"], "echo");
}

// ---------------------------------------------------------------- /turns

#[tokio::test]
async fn turns_are_grouped_by_turn_id() {
    let harness = Harness::new();
    let thread_id = harness.create_thread().await;
    let thread = thread_id.parse::<ThreadId>().unwrap();
    // 同一线程一次只允许一个 running run：起一个、等它结束、再起下一个。
    for index in 1..=2 {
        harness.start_turn(&thread_id).await;
        wait_for_finished_turns(&harness.state, thread, index).await;
    }

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{thread_id}/turns"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["thread_id"], thread_id);
    let turns = body["turns"]
        .as_array()
        .unwrap_or_else(|| panic!("turns 必须是数组: {body}"));
    // 两个回合 = 两组，按阅读顺序 1、2。
    assert_eq!(turns.len(), 2, "两个回合必须派生成两组: {body}");
    assert_eq!(turns[0]["turn_index"], 1);
    assert_eq!(turns[1]["turn_index"], 2);
    for turn in turns {
        // 没有 checkpoint 机制：诚实给 null，不编造 id 让前端发失败的 fork。
        assert!(turn["edit_checkpoint_id"].is_null());
        assert!(turn["regenerate_checkpoint_id"].is_null());
        assert!(turn["turn_id"].as_str().is_some());
    }
}

#[tokio::test]
async fn turns_of_a_missing_thread_is_a_404_with_message() {
    let harness = Harness::new();
    let missing = ThreadId::now();
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{missing}/turns"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "thread_not_found");
    assert!(!detail_message(&body).is_empty());
}

// ---------------------------------------------------------------- /cancel

#[tokio::test]
async fn cancel_stops_a_running_turn() {
    let harness = Harness::with_model(Arc::new(SlowLoopModel));
    let thread_id = harness.create_thread().await;
    let thread = thread_id.parse::<ThreadId>().unwrap();
    let turn_id = harness.start_turn(&thread_id).await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/cancel"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], true);
    assert_eq!(body["thread_id"], thread_id);
    assert!(
        body["message"].as_str().is_some_and(|m| !m.is_empty()),
        "CancelOutcome.message 必须是字符串: {body}"
    );

    wait_run_status(&harness.state, thread, turn_id, TurnStatus::Cancelled).await;
}

#[tokio::test]
async fn cancel_without_a_running_turn_is_200_and_idempotent() {
    let harness = Harness::new();
    let thread_id = harness.create_thread().await;
    for attempt in 0..2 {
        let (status, body) = harness
            .send(
                "POST",
                &format!("/api/v1/threads/{thread_id}/cancel"),
                Some(ALICE),
                None,
            )
            .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "第 {attempt} 次：没有 running run 也必须 200（不能 404 让前端弹错）: {body}"
        );
        assert_eq!(body["cancelled"], false);
        assert_eq!(body["state"], "no_active_run");
        assert!(
            body["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{body}"
        );
    }
}

#[tokio::test]
async fn cancel_naming_another_run_does_not_lie() {
    let harness = Harness::with_model(Arc::new(SlowLoopModel));
    let thread_id = harness.create_thread().await;
    let thread = thread_id.parse::<ThreadId>().unwrap();
    let turn_id = harness.start_turn(&thread_id).await;

    let other = roostbot_core::RunId::now();
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/cancel?run_id={other}"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["cancelled"], false,
        "指定的 run 不是在跑的那个：不能谎报成功"
    );
    assert_eq!(body["state"], "another_run_active");

    // 收尾：真的停掉这个回合，别让 1s 一步的循环拖住测试进程。
    let (_, stopped) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/cancel"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(stopped["cancelled"], true, "{stopped}");
    wait_run_status(&harness.state, thread, turn_id, TurnStatus::Cancelled).await;
}

// ---------------------------------------------------------------- 旧路径不回归

#[tokio::test]
async fn legacy_v1_paths_still_answer() {
    let harness = Harness::new();
    let thread_id = harness.create_thread().await;
    for (method, path) in [
        ("GET", "/api/v1/features".to_owned()),
        // 故意用 billing：另一个测试只改 artifacts，避免全局覆盖表互踩。
        ("PUT", "/api/v1/features/billing".to_owned()),
        ("GET", "/api/v1/models".to_owned()),
        ("GET", "/v1/models".to_owned()),
        ("GET", "/api/v1/threads".to_owned()),
        ("GET", format!("/api/v1/threads/{thread_id}")),
        ("GET", "/api/v1/workspaces".to_owned()),
    ] {
        let body = if method == "PUT" {
            Some(json!({ "enabled": true }))
        } else {
            None
        };
        let (status, response) = harness.send(method, &path, Some(ALICE), body).await;
        assert!(
            status.is_success(),
            "{method} {path} 回归了: {status} {response}"
        );
    }
}

#[tokio::test]
async fn every_error_detail_has_a_string_message() {
    let harness = Harness::new();
    // 字符串变体（400）+ 结构化变体（404）各抽一条，前端只看 detail.message。
    let (status, body) = harness
        .send("GET", "/api/v1/threads/not-a-uuid", Some(ALICE), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!detail_message(&body).is_empty(), "{body}");

    let (status, body) = harness.send("GET", "/api/v1/threads", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!detail_message(&body).is_empty(), "{body}");

    let (status, body) = harness
        .send(
            "PUT",
            "/api/v1/features/nope",
            Some(ALICE),
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!detail_message(&body).is_empty(), "{body}");
}
